use crate::{processor::Ramp, state::State};
use muz_rt::*;
use muz_types::*;

const TILE: usize = 256;
pub type RackBranch = Vec<Box<dyn AudioKernel>>;
pub struct RackKernel {
    id: NodeId,
    rate: u32,
    branches: Vec<RackBranch>,
    mix: Ramp,
    initial: f32,
    align: Vec<Vec<[f32; 2]>>,
    cursors: Vec<u32>,
    latency: u32,
}
impl RackKernel {
    pub fn new(id: NodeId, rate: u32, branches: Vec<RackBranch>) -> Self {
        let delays: Vec<_> = branches
            .iter()
            .map(|b| {
                b.iter()
                    .fold(0u32, |n, k| n.saturating_add(k.latency_frames()))
            })
            .collect();
        let latency = delays.iter().copied().max().unwrap_or(0);
        let align = delays
            .into_iter()
            .chain([0])
            .map(|d| vec![[0.; 2]; (latency - d) as usize])
            .collect();
        let cursors = vec![0; branches.len() + 1];
        Self {
            id,
            rate,
            branches,
            mix: Ramp {
                value: 1.,
                target: 1.,
                remaining: 0,
            },
            initial: 1.,
            latency,
            align,
            cursors,
        }
    }
    pub(crate) fn configure(&mut self, mix: f32) {
        self.initial = mix;
        self.mix.set(mix, 0);
    }
}
fn aligned(buffer: &mut [[f32; 2]], cursor: &mut u32, input: [f32; 2]) -> [f32; 2] {
    if buffer.is_empty() {
        return input;
    }
    let i = *cursor as usize % buffer.len();
    *cursor = ((i + 1) % buffer.len()) as u32;
    std::mem::replace(&mut buffer[i], input)
}
impl SnapshotBlob for RackKernel {
    fn snapshot_byte_len(&self) -> usize {
        10 + self.mix.bytes()
            + self.cursors.bytes()
            + self.align.bytes()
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
        w.write_header(0x52434b32, 1, rate)?;
        self.mix.encode(&mut w)?;
        self.cursors.encode(&mut w)?;
        self.align.encode(&mut w)?;
        let mut pos = w.position();
        for k in self.branches.iter().flatten() {
            pos += k.write_snapshot(rate, &mut dst[pos..])?;
        }
        Ok(pos)
    }
    fn read_snapshot(&mut self, rate: u32, src: &[u8]) -> Result<(), SnapshotError> {
        let mut r = SnapshotReader::new(src);
        r.read_header(0x52434b32, 1, rate)?;
        let required = self.snapshot_byte_len();
        if src.len() < required {
            return Err(SnapshotError::BufferTooSmall {
                required_bytes: required,
            });
        }
        self.mix.decode(&mut r)?;
        self.cursors.decode(&mut r)?;
        self.align.decode(&mut r)?;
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
        self.rate = rate;
        self.mix.set(self.initial, 0);
        self.cursors.fill(0);
        for b in &mut self.align {
            b.fill([0.; 2]);
        }
        for k in self.branches.iter_mut().flatten() {
            k.reset(rate);
        }
    }
    fn process(&mut self, t: TransportSlice, events: &[GestureEvent], a: &mut AudioBlock<'_>) {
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
            let tick = |i: usize| {
                ScoreTick(
                    t.start_tick.0
                        + (((t.end_tick.0 as i128 - t.start_tick.0 as i128) * i as i128
                            / a.frames as i128) as i64),
                )
            };
            let slice = TransportSlice {
                start_frame: t.start_frame + start as u64,
                frames: n as u32,
                start_tick: tick(start),
                end_tick: tick(start + n),
            };
            for (b, chain) in self.branches.iter_mut().enumerate() {
                let mut input = dry;
                let mut output = [[0.; TILE]; 2];
                for k in chain {
                    let [l, r] = &mut output;
                    k.process(
                        slice,
                        &[],
                        &mut AudioBlock {
                            inputs: &[&input[0][..n], &input[1][..n]],
                            outputs: &mut [&mut l[..n], &mut r[..n]],
                            sidechain: if a.sidechain.is_empty() { &[] } else { &sc },
                            frames: n,
                            sample_rate: a.sample_rate,
                        },
                    );
                    std::mem::swap(&mut input, &mut output);
                }
                for i in 0..n {
                    let y = aligned(
                        &mut self.align[b],
                        &mut self.cursors[b],
                        [input[0][i], input[1][i]],
                    );
                    for ch in 0..2 {
                        sum[ch][i] += y[ch];
                    }
                }
            }
            for i in 0..n {
                while let Some(e) = ev.next_if(|e| e.sample_offset as usize <= start + i) {
                    match e.kind {
                        GestureKind::ParamSet {
                            param: ParamIdx(0),
                            value,
                        } => self.mix.set(value, 0),
                        GestureKind::ParamLinearRamp {
                            param: ParamIdx(0),
                            target,
                            duration_frames,
                        } => self.mix.set(target, duration_frames),
                        _ => {}
                    }
                }
                let last = self.branches.len();
                let x = aligned(
                    &mut self.align[last],
                    &mut self.cursors[last],
                    [dry[0][i], dry[1][i]],
                );
                for (ch, out) in a.outputs.iter_mut().enumerate() {
                    let c = ch % 2;
                    out[start + i] = if last == 0 {
                        x[c]
                    } else {
                        x[c] + self.mix.value.clamp(0., 1.) * (sum[c][i] - x[c])
                    };
                }
                self.mix.advance();
            }
        }
    }
}
