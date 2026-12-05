//! The one table of what each instruction reads and owns. Validation, the
//! arena plan, tile eligibility and the native code generator all read it, so
//! a new `PatchOp` variant is described once.

use muz_types::{PatchOp, PatchProgram};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Footprint {
    inputs: [u16; 5],
    count: u8,
    /// State-arena slots the instruction owns, as `(first, count)`.
    pub(crate) state: Option<(u16, usize)>,
    /// Whether the instruction keeps a plan node.
    pub(crate) node: bool,
    /// The delay line the instruction reads or writes.
    pub(crate) delay: Option<u16>,
    /// A register read after every instruction has run, which may therefore
    /// name a later instruction.
    pub(crate) deferred: Option<u16>,
    /// Whether the instruction's constant operands are acceptable.
    pub(crate) constants_ok: bool,
}

impl Footprint {
    fn reads(inputs: &[u16]) -> Self {
        let mut all = [0; 5];
        all[..inputs.len()].copy_from_slice(inputs);
        Self {
            inputs: all,
            count: inputs.len() as u8,
            state: None,
            node: false,
            delay: None,
            deferred: None,
            constants_ok: true,
        }
    }
    fn state(mut self, slot: u16, count: usize) -> Self {
        self.state = Some((slot, count));
        self
    }
    fn node(mut self, node: bool) -> Self {
        self.node = node;
        self
    }
    fn delay(mut self, slot: u16) -> Self {
        self.delay = Some(slot);
        self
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

pub(crate) fn footprint(op: &PatchOp, p: &PatchProgram) -> Footprint {
    use PatchOp::*;
    let none = Footprint::reads(&[]);
    match *op {
        Const(_) | Param(_) | NoteFreq | NoteVelocity | NoteGate | DetuneRatio { .. } => none,
        AudioInL
        | AudioInR
        | TargetFreq
        | NoteAge
        | SongBeats
        | SongSeconds
        | Tempo
        | SampleRate
        | NoteExpr { .. } => none,
        KeysHeld { .. } => none.node(true),
        Add(a, b) | Sub(a, b) | Mul(a, b) | Div(a, b) => Footprint::reads(&[a, b]),
        Tanh(x) | Abs(x) | Recip(x) | Exp2(x) | Log2(x) | Sqrt(x) => Footprint::reads(&[x]),
        Clip { src, min, max } => Footprint::reads(&[src]).when(min <= max),
        Clamp { src, min, max } => Footprint::reads(&[src, min, max]),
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
        } => Footprint::reads(&[freq, position, warp])
            .state(state_slot, 1)
            .when(usize::from(table_idx) < p.wavetables.len() && warp_mode <= 4),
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
        EnvAdsr { state_slot, .. } => none.state(state_slot, 4),
        Mseg { state_slot, .. } => none.state(state_slot, 1).node(true),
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
            speed,
            channel,
        } => Footprint::reads(&[speed])
            .state(state_slot, 1)
            .node(true)
            .when(channel <= 2),
        WaveguideString {
            delay_slot,
            excite,
            freq_hz,
            feedback,
            damping,
        } => Footprint::reads(&[excite, freq_hz, feedback, damping]).delay(delay_slot),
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
