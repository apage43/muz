use crate::{
    fx::{balance, follow},
    processor::{Ramp, db_gain},
    state::State,
};
use muz_rt::*;
use muz_types::devices::param::fx_rack;
use muz_types::*;

const TILE: usize = 256;
pub type RackBranch = Vec<Box<dyn AudioKernel>>;
pub struct RackKernel {
    id: NodeId,
    rate: u32,
    branches: Vec<RackBranch>,
    params: [Ramp; 2],
    initial: [f32; 2],
    align: Vec<Vec<[f32; 2]>>,
    cursors: Vec<u32>,
    latency: u32,
    branch_mix: Vec<BranchMix>,
    mods: Vec<Modulation>,
    mod_events: Vec<GestureEvent>,
    /// The branch devices' parameter layout: automation of a flattened index
    /// past the rack's own parameters is routed to the device it names.
    layout: RackSpec,
}
impl RackKernel {
    pub fn new(id: NodeId, rate: u32, branches: Vec<RackBranch>) -> Self {
        let (latency, align) = alignment(&branches);
        let cursors = vec![0; branches.len() + 1];
        let branch_mix = vec![BranchMix::default(); branches.len()];
        Self {
            id,
            rate,
            branches,
            params: [
                Ramp {
                    value: 1.,
                    target: 1.,
                    remaining: 0,
                },
                Ramp::default(),
            ],
            initial: [1., 0.],
            latency,
            align,
            cursors,
            branch_mix,
            mods: Vec::new(),
            mod_events: Vec::new(),
            layout: RackSpec::default(),
        }
    }
    pub fn from_spec(id: NodeId, rate: u32, spec: &RackSpec) -> Result<Self, crate::KernelError> {
        Self::on_timeline(id, rate, spec, None)
    }
    pub(crate) fn on_timeline(
        id: NodeId,
        rate: u32,
        spec: &RackSpec,
        clock: Option<&muz_types::TempoMap>,
    ) -> Result<Self, crate::KernelError> {
        let branches = spec
            .branches
            .iter()
            .map(|b| {
                b.devices
                    .iter()
                    .map(|d| {
                        crate::instantiate_on_timeline(d, rate, clock).map(|built| built.kernel)
                    })
                    .collect::<Result<RackBranch, _>>()
            })
            .collect::<Result<_, _>>()?;
        let mut rack = Self::new(id, rate, branches);
        for (mix, b) in rack.branch_mix.iter_mut().zip(&spec.branches) {
            mix.gain_db = b.gain_db;
            mix.pan = b.pan;
        }
        for m in &spec.modulations {
            let bi = m.target.branch_index as usize;
            let di = m.target.device_index as usize;
            let Some(branch) = spec.branches.get(bi) else {
                continue;
            };
            let target = if let Some(d) = branch.devices.get(di) {
                let param = if m.target.param_id.is_empty() {
                    m.target.param
                } else if let Some(p) = d.spec.params.iter().find(|p| p.id == m.target.param_id) {
                    p.index
                } else {
                    continue;
                };
                Target::Device(di, param)
            } else if di == u16::MAX as usize {
                // The frozen branch schema has no device index for the branch's mix controls.
                let name = if m.target.param_id.is_empty() {
                    ["gain_db", "pan", "mute", "invert"]
                        .get(m.target.param.0 as usize)
                        .copied()
                        .unwrap_or("")
                } else {
                    &m.target.param_id
                };
                match name {
                    "gain_db" => Target::Gain,
                    "pan" => Target::Pan,
                    "mute" => Target::Mute,
                    "invert" => Target::Invert,
                    _ => continue,
                }
            } else {
                continue;
            };
            rack.mods.push(Modulation {
                spec: m.clone(),
                target,
                envelope: 0.,
                values: [0.; TILE],
            });
        }
        rack.mod_events = Vec::with_capacity((rack.mods.len() + 1) * TILE);
        rack.layout = spec.clone();
        Ok(rack)
    }

    pub(crate) fn configure(&mut self, values: [f32; 2]) {
        self.initial = values;
        for (ramp, value) in self.params.iter_mut().zip(values) {
            ramp.set(value, 0);
        }
    }
}
#[derive(Clone, Copy, Default)]
struct BranchMix {
    gain_db: f32,
    pan: f32,
    mute: bool,
    invert: bool,
}
impl BranchMix {
    fn gain(self) -> f32 {
        if self.mute {
            0.
        } else {
            db_gain(self.gain_db.clamp(-160., 48.)) * if self.invert { -1. } else { 1. }
        }
    }
}

enum Target {
    Device(usize, ParamIdx),
    Gain,
    Pan,
    Mute,
    Invert,
}
struct Modulation {
    spec: RackModSpec,
    target: Target,
    envelope: f32,
    values: [f32; TILE],
}
payload!(Modulation, envelope);
impl Modulation {
    fn value(&mut self, frame: u64, rate: f32, input: f32) -> f32 {
        use RackModSource::*;
        let s = &self.spec;
        let phase = ((frame as f64 * f64::from(s.rate_hz) / f64::from(rate) + f64::from(s.phase))
            .rem_euclid(1.)) as f32;
        let wave = match s.source {
            LfoSine => (std::f32::consts::TAU * phase).sin(),
            LfoTriangle => 1. - 4. * (phase - 0.5).abs(),
            LfoSaw => 2. * phase - 1.,
            LfoSquare => {
                if phase < 0.5 {
                    1.
                } else {
                    -1.
                }
            }
            EnvelopeFollower => {
                self.envelope = follow(self.envelope, input, s.attack_ms, s.release_ms, rate);
                self.envelope
            }
        };
        s.base_value + s.depth * wave
    }
}

/// `kind` addressed to parameter of device `device` in branch `branch`, when
/// it is a parameter event whose flattened rack index names that device.
fn inner_event(
    layout: &RackSpec,
    kind: GestureKind,
    branch: usize,
    device: usize,
) -> Option<GestureKind> {
    let (param, retarget): (ParamIdx, fn(GestureKind, ParamIdx) -> GestureKind) = match kind {
        GestureKind::ParamSet { param, .. } => (param, |k, p| match k {
            GestureKind::ParamSet { value, .. } => GestureKind::ParamSet { param: p, value },
            other => other,
        }),
        GestureKind::ParamLinearRamp { param, .. } => (param, |k, p| match k {
            GestureKind::ParamLinearRamp {
                target,
                duration_frames,
                ..
            } => GestureKind::ParamLinearRamp {
                param: p,
                target,
                duration_frames,
            },
            other => other,
        }),
        _ => return None,
    };
    let (b, d, inner) = layout.locate_inner_param(param)?;
    ((b, d) == (branch, device)).then(|| retarget(kind, inner))
}

pub(crate) fn subslice(t: TransportSlice, start: usize, n: usize) -> TransportSlice {
    let tick = |i: usize| {
        ScoreTick(
            (i128::from(t.start_tick.0)
                + (i128::from(t.end_tick.0) - i128::from(t.start_tick.0)) * i as i128
                    / i128::from(t.frames.max(1))) as i64,
        )
    };
    TransportSlice {
        start_frame: t.start_frame + start as u64,
        frames: n as u32,
        start_tick: tick(start),
        end_tick: tick(start + n),
    }
}

fn alignment(branches: &[RackBranch]) -> (u32, Vec<Vec<[f32; 2]>>) {
    let delays: Vec<_> = branches
        .iter()
        .map(|branch| {
            branch
                .iter()
                .fold(0u32, |sum, k| sum.saturating_add(k.latency_frames()))
        })
        .collect();
    let latency = delays.iter().copied().max().unwrap_or(0);
    let align = delays
        .into_iter()
        .chain([0])
        .map(|delay| vec![[0.; 2]; (latency - delay) as usize])
        .collect();
    (latency, align)
}

pub(crate) fn aligned(buffer: &mut [[f32; 2]], cursor: &mut u32, input: [f32; 2]) -> [f32; 2] {
    if buffer.is_empty() {
        return input;
    }
    let i = *cursor as usize % buffer.len();
    *cursor = ((i + 1) % buffer.len()) as u32;
    std::mem::replace(&mut buffer[i], input)
}
impl SnapshotBlob for RackKernel {
    fn snapshot_byte_len(&self) -> usize {
        10 + self.params.bytes()
            + self.cursors.bytes()
            + self.align.bytes()
            + self.mods.bytes()
            + self
                .branches
                .iter()
                .flatten()
                .map(|k| k.snapshot_byte_len())
                .sum::<usize>()
    }
    fn write_snapshot(&self, rate: u32, dst: &mut [u8]) -> Result<usize, SnapshotError> {
        if self.rate != rate {
            return Err(SnapshotError::SampleRateMismatch {
                expected: self.rate,
                found: rate,
            });
        }
        let required = self.snapshot_byte_len();
        if dst.len() < required {
            return Err(SnapshotError::BufferTooSmall {
                required_bytes: required,
            });
        }
        let mut w = SnapshotWriter::new(dst);
        w.write_header(0x52434b32, 3, rate)?;
        self.params.encode(&mut w)?;
        self.cursors.encode(&mut w)?;
        self.align.encode(&mut w)?;
        self.mods.encode(&mut w)?;
        let mut pos = w.position();
        for k in self.branches.iter().flatten() {
            pos += k.write_snapshot(rate, &mut dst[pos..])?;
        }
        Ok(pos)
    }
    fn read_snapshot(&mut self, rate: u32, src: &[u8]) -> Result<(), SnapshotError> {
        let mut r = SnapshotReader::new(src);
        r.read_header(0x52434b32, 3, rate)?;
        if rate != self.rate {
            return Err(SnapshotError::SampleRateMismatch {
                expected: self.rate,
                found: rate,
            });
        }
        let required = self.snapshot_byte_len();
        if src.len() < required {
            return Err(SnapshotError::BufferTooSmall {
                required_bytes: required,
            });
        }
        self.params.decode(&mut r)?;
        self.cursors.decode(&mut r)?;
        self.align.decode(&mut r)?;
        self.mods.decode(&mut r)?;
        for k in self.branches.iter_mut().flatten() {
            k.read_snapshot(rate, r.read_bytes(k.snapshot_byte_len())?)?;
        }
        Ok(())
    }
}
impl AudioKernel for RackKernel {
    fn node_id(&self) -> NodeId {
        self.id
    }
    fn latency_frames(&self) -> u32 {
        self.latency
    }
    fn horizon(&self) -> RenderHorizon {
        RenderHorizon::ExactCheckpoint {
            prefix_digest: 0,
            max_interval_frames: self.rate.into(),
        }
    }
    fn reset(&mut self, rate: u32) {
        self.configure(self.initial);
        for m in &mut self.mods {
            m.envelope = 0.;
        }
        self.cursors.fill(0);
        for k in self.branches.iter_mut().flatten() {
            k.reset(rate);
        }
        if self.rate != rate {
            self.rate = rate;
            (self.latency, self.align) = alignment(&self.branches);
        } else {
            for b in &mut self.align {
                b.fill([0.; 2]);
            }
        }
    }
    fn process(
        &mut self,
        t: TransportSlice,
        events: &[GestureEvent],
        a: &mut AudioBlock<'_>,
    ) -> ProcessStatus {
        if self.branches.is_empty()
            && events.is_empty()
            && self.params.iter().all(|ramp| ramp.remaining == 0)
            && self.params[fx_rack::GAIN_DB].value == 0.
        {
            for (ch, out) in a.outputs.iter_mut().enumerate() {
                if let Some(input) = a.inputs.get(ch % 2).or(a.inputs.first()) {
                    out[..a.frames].copy_from_slice(&input[..a.frames]);
                } else {
                    out[..a.frames].fill(0.);
                }
            }
            return ProcessStatus::SOUNDING;
        }
        let mut latency_changed = false;
        let mut ev = events.iter().peekable();
        for start in (0..a.frames).step_by(TILE) {
            let n = TILE.min(a.frames - start);
            let range = start..start + n;
            let channel = |inputs: &[&[f32]], ch: usize| {
                let mut tile = [0.; TILE];
                if let Some(x) = inputs.get(ch).or(inputs.first()) {
                    tile[..n].copy_from_slice(&x[range.clone()]);
                }
                tile
            };
            let dry: [_; 2] = std::array::from_fn(|i| channel(a.inputs, i));
            let side: [_; 2] = std::array::from_fn(|i| channel(a.sidechain, i));
            let sc = [&side[0][..n], &side[1][..n]];
            let mut sum = [[0.; TILE]; 2];
            let slice = subslice(t, start, n);
            let detector = if a.sidechain.is_empty() { &dry } else { &side };
            for m in &mut self.mods {
                // The index walks several parallel arrays at once.
                #[allow(clippy::needless_range_loop)]
                for i in 0..n {
                    let level = detector[0][i].abs().max(detector[1][i].abs());
                    m.values[i] =
                        m.value(slice.start_frame + i as u64, self.rate.max(1) as f32, level);
                }
            }
            for (b, chain) in self.branches.iter_mut().enumerate() {
                let mut input = dry;
                let mut output = [[0.; TILE]; 2];
                for (d, k) in chain.iter_mut().enumerate() {
                    self.mod_events.clear();
                    let sources = self.mods.iter().filter_map(|m| {
                        if let Target::Device(di, param) = m.target
                            && m.spec.target.branch_index as usize == b
                            && di == d
                        {
                            Some((m, param))
                        } else {
                            None
                        }
                    });
                    // Automation of this device's parameters, in tile frames.
                    let layout = &self.layout;
                    let mut automation = events
                        .iter()
                        .filter_map(|e| {
                            let offset = (e.sample_offset as usize).checked_sub(start)?;
                            let kind = inner_event(layout, e.kind, b, d)?;
                            (offset < n).then_some(GestureEvent {
                                sample_offset: offset as u32,
                                kind,
                            })
                        })
                        .peekable();
                    let modulated = sources.clone().next().is_some();
                    if modulated || automation.peek().is_some() {
                        for i in 0..n {
                            while let Some(e) =
                                automation.next_if(|e| e.sample_offset as usize <= i)
                            {
                                self.mod_events.push(e);
                            }
                            for (m, param) in sources.clone() {
                                self.mod_events.push(GestureEvent {
                                    sample_offset: i as u32,
                                    kind: GestureKind::ParamSet {
                                        param,
                                        value: m.values[i],
                                    },
                                });
                            }
                        }
                    }
                    let [l, r] = &mut output;
                    latency_changed |= k
                        .process(
                            slice,
                            &self.mod_events,
                            &mut AudioBlock {
                                inputs: &[&input[0][..n], &input[1][..n]],
                                outputs: &mut [&mut l[..n], &mut r[..n]],
                                sidechain: if a.sidechain.is_empty() { &[] } else { &sc },
                                frames: n,
                            },
                        )
                        .latency_changed;
                    std::mem::swap(&mut input, &mut output);
                }
                let branch_mods = self.mods.iter().filter(|m| {
                    m.spec.target.branch_index as usize == b
                        && !matches!(m.target, Target::Device(..))
                });
                if branch_mods.clone().next().is_none() && self.align[b].is_empty() {
                    let mix = self.branch_mix[b];
                    let gain = mix.gain();
                    let balance = balance([1.; 2], mix.pan);
                    for ch in 0..2 {
                        for i in 0..n {
                            sum[ch][i] += (input[ch][i] * gain) * balance[ch];
                        }
                    }
                    continue;
                }
                let static_gain = branch_mods
                    .clone()
                    .next()
                    .is_none()
                    .then(|| self.branch_mix[b].gain());
                for i in 0..n {
                    let mut mix = self.branch_mix[b];
                    for m in branch_mods.clone() {
                        let value = m.values[i];
                        match m.target {
                            Target::Gain => mix.gain_db = value,
                            Target::Pan => mix.pan = value,
                            Target::Mute => mix.mute = value >= 0.5,
                            Target::Invert => mix.invert = value >= 0.5,
                            Target::Device(..) => unreachable!(),
                        }
                    }
                    let gain = static_gain.unwrap_or_else(|| mix.gain());
                    let y = aligned(
                        &mut self.align[b],
                        &mut self.cursors[b],
                        balance([input[0][i] * gain, input[1][i] * gain], mix.pan),
                    );
                    for ch in 0..2 {
                        sum[ch][i] += y[ch];
                    }
                }
            }
            let last = self.branches.len();
            if events.is_empty()
                && self.params.iter().all(|r| r.remaining == 0)
                && self.align[last].is_empty()
            {
                let gain = db_gain(self.params[fx_rack::GAIN_DB].value);
                let mix = self.params[fx_rack::MIX].value.clamp(0., 1.);
                for (ch, out) in a.outputs.iter_mut().enumerate() {
                    let c = ch % 2;
                    for i in 0..n {
                        let x = dry[c][i];
                        out[start + i] = gain
                            * if last == 0 {
                                x
                            } else {
                                x + mix * (sum[c][i] - x)
                            };
                    }
                }
                continue;
            }
            for i in 0..n {
                while let Some(e) = ev.next_if(|e| e.sample_offset as usize <= start + i) {
                    let (param, value, frames) = match e.kind {
                        GestureKind::ParamSet { param, value } => (param, value, 0),
                        GestureKind::ParamLinearRamp {
                            param,
                            target,
                            duration_frames,
                        } => (param, target, duration_frames),
                        _ => continue,
                    };
                    if let Some(ramp) = self.params.get_mut(param.0 as usize) {
                        ramp.set(value, frames);
                    }
                }
                let last = self.branches.len();
                let x = aligned(
                    &mut self.align[last],
                    &mut self.cursors[last],
                    [dry[0][i], dry[1][i]],
                );
                let gain = db_gain(self.params[fx_rack::GAIN_DB].value);
                for (ch, out) in a.outputs.iter_mut().enumerate() {
                    let c = ch % 2;
                    out[start + i] = gain
                        * if last == 0 {
                            x[c]
                        } else {
                            x[c] + self.params[fx_rack::MIX].value.clamp(0., 1.)
                                * (sum[c][i] - x[c])
                        };
                }
                for ramp in &mut self.params {
                    ramp.advance();
                }
            }
        }
        ProcessStatus::SOUNDING.with_latency_change(latency_changed)
    }
}
