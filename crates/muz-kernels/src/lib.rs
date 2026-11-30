//! Native DSP instruments and effects (`StudioSynth`, `Sampler`, native SFZ,
//! lexical-`node` `voice_patch` interpreter & Cranelift `patch_jit`, waveguides,
//! convolution, dynamics, EQ, reverb, delay) implementing `muz_rt::AudioKernel`.

use muz_rt::{AudioBlock, AudioKernel, SnapshotBlob, SnapshotError};
use muz_types::{GestureEvent, NodeId, RenderHorizon, TransportSlice};

pub struct GainKernel {
    node_id: NodeId,
    linear_gain: f32,
}

impl GainKernel {
    pub const fn new(node_id: NodeId, linear_gain: f32) -> Self {
        Self {
            node_id,
            linear_gain,
        }
    }
}

impl SnapshotBlob for GainKernel {
    fn snapshot_byte_len(&self) -> usize {
        4
    }

    fn write_snapshot(&self, _sample_rate: u32, dst: &mut [u8]) -> Result<usize, SnapshotError> {
        if dst.len() < 4 {
            return Err(SnapshotError::BufferTooSmall { required_bytes: 4 });
        }
        dst[..4].copy_from_slice(&self.linear_gain.to_le_bytes());
        Ok(4)
    }

    fn read_snapshot(&mut self, _sample_rate: u32, src: &[u8]) -> Result<(), SnapshotError> {
        if src.len() < 4 {
            return Err(SnapshotError::CorruptPayload);
        }
        let mut bytes = [0_u8; 4];
        bytes.copy_from_slice(&src[..4]);
        self.linear_gain = f32::from_le_bytes(bytes);
        Ok(())
    }
}

impl AudioKernel for GainKernel {
    fn node_id(&self) -> NodeId {
        self.node_id
    }

    fn horizon(&self) -> RenderHorizon {
        RenderHorizon::ExactFiniteHistory { frames: 0 }
    }

    fn reset(&mut self, _sample_rate: u32) {}

    fn process(
        &mut self,
        _transport: TransportSlice,
        _events: &[GestureEvent],
        audio: &mut AudioBlock<'_>,
    ) {
        let g = self.linear_gain;
        for (ch_idx, out_ch) in audio.outputs.iter_mut().enumerate() {
            if let Some(in_ch) = audio.inputs.get(ch_idx) {
                for (dst, &src) in out_ch[..audio.frames].iter_mut().zip(&in_ch[..audio.frames]) {
                    *dst = src * g;
                }
            } else {
                out_ch[..audio.frames].fill(0.0);
            }
        }
    }
}
