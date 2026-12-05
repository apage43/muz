//! Sample-accurate song-time playback of synthesized vocal audio, so offline
//! renders and live playback can run vocals through a track's insert chain.

use crate::vocal_runner::{VocalError, VocalRenderOutput, decode_wav};
use muz_rt::{AudioBlock, AudioKernel, ProcessStatus, SnapshotBlob, SnapshotError};
use muz_types::{GestureEvent, NodeId, RenderHorizon, TransportSlice};
use std::io::BufReader;
use std::path::Path;
use std::sync::Arc;

/// Longest file loaded, in seconds.
const MAX_SECONDS: usize = 3600;
const SNAPSHOT_MAGIC: &[u8; 4] = b"MZVP";
/// Magic, sample rate, content id, start frame.
const SNAPSHOT_LEN: usize = 24;

/// Immutable stereo audio at one sample rate.
#[derive(Clone, Debug, PartialEq)]
pub struct VocalAudioBuffer {
    sample_rate: u32,
    left: Box<[f32]>,
    right: Box<[f32]>,
}

impl VocalAudioBuffer {
    pub fn new(sample_rate: u32, left: Vec<f32>, right: Vec<f32>) -> Result<Self, VocalError> {
        if left.len() != right.len() {
            return Err(VocalError::ChannelLengthMismatch {
                left: left.len(),
                right: right.len(),
            });
        }
        if sample_rate == 0 {
            return Err(VocalError::InvalidRequest);
        }
        Ok(Self {
            sample_rate,
            left: left.into(),
            right: right.into(),
        })
    }

    pub fn from_render(render: VocalRenderOutput) -> Result<Self, VocalError> {
        Self::new(render.sample_rate, render.left, render.right)
    }

    /// Wraps `render`, resampling smoothly to `target_sample_rate` when the playback
    /// hardware runs at a different rate than the canonical cached vocal sample rate.
    pub fn from_render_resampled(
        render: VocalRenderOutput,
        target_sample_rate: u32,
    ) -> Result<Self, VocalError> {
        if target_sample_rate == 0 {
            return Err(VocalError::InvalidRequest);
        }
        if render.sample_rate == target_sample_rate {
            return Self::from_render(render);
        }
        if render.left.len() != render.right.len() {
            return Err(VocalError::ChannelLengthMismatch {
                left: render.left.len(),
                right: render.right.len(),
            });
        }
        if render.sample_rate == 0 {
            return Err(VocalError::InvalidRequest);
        }
        let left = resample_channel(&render.left, render.sample_rate, target_sample_rate);
        let right = resample_channel(&render.right, render.sample_rate, target_sample_rate);
        Self::new(target_sample_rate, left, right)
    }

    /// Loads a PCM or float WAV already at `sample_rate`; mono is duplicated.
    pub fn load_wav(path: &Path, sample_rate: u32) -> Result<Self, VocalError> {
        let file = std::fs::File::open(path)?;
        let limit = (sample_rate as usize).saturating_mul(MAX_SECONDS);
        let (left, right) = decode_wav(BufReader::new(file), sample_rate, limit)?;
        Self::new(sample_rate, left, right)
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn frames(&self) -> usize {
        self.left.len()
    }

    pub fn left(&self) -> &[f32] {
        &self.left
    }

    pub fn right(&self) -> &[f32] {
        &self.right
    }

    /// Fills both outputs with the audio from `position` (which may precede the
    /// buffer), writing silence outside it. Never allocates.
    pub fn read(&self, position: i64, left: &mut [f32], right: &mut [f32]) {
        copy_from(&self.left, position, left);
        copy_from(&self.right, position, right);
    }

    fn sample(channel: &[f32], position: i64) -> f32 {
        usize::try_from(position)
            .ok()
            .and_then(|i| channel.get(i).copied())
            .unwrap_or(0.0)
    }

    fn content_id(&self) -> u64 {
        self.left
            .iter()
            .chain(&self.right)
            .fold(0xcbf2_9ce4_8422_2325, |hash, sample| {
                (hash ^ u64::from(sample.to_bits())).wrapping_mul(0x100_0000_01b3)
            })
    }
}

fn resample_channel(src: &[f32], src_rate: u32, dst_rate: u32) -> Vec<f32> {
    if src.is_empty() || src_rate == dst_rate {
        return src.to_vec();
    }
    let out_len = ((src.len() as f64) * f64::from(dst_rate) / f64::from(src_rate)).round() as usize;
    if out_len == 0 {
        return Vec::new();
    }
    let step = f64::from(src_rate) / f64::from(dst_rate);
    let last = src.len() - 1;
    let at = |i: isize| src[i.clamp(0, last as isize) as usize];
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let pos = i as f64 * step;
        let idx = pos.floor() as isize;
        let t = (pos - idx as f64) as f32;
        // Catmull-Rom cubic interpolation for clean pitch/timing preservation.
        let y0 = at(idx - 1);
        let y1 = at(idx);
        let y2 = at(idx + 1);
        let y3 = at(idx + 2);
        let a0 = -0.5 * y0 + 1.5 * y1 - 1.5 * y2 + 0.5 * y3;
        let a1 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
        let a2 = -0.5 * y0 + 0.5 * y2;
        let a3 = y1;
        out.push(((a0 * t + a1) * t + a2) * t + a3);
    }
    out
}

fn copy_from(source: &[f32], position: i64, out: &mut [f32]) {
    out.fill(0.0);
    // Frames of silence before the buffer begins.
    let lead = usize::try_from(position.saturating_neg())
        .unwrap_or(0)
        .min(out.len());
    let from = usize::try_from(position).unwrap_or(0).min(source.len());
    let n = (out.len() - lead).min(source.len() - from);
    out[lead..lead + n].copy_from_slice(&source[from..from + n]);
}

/// Instrument-position kernel playing a [`VocalAudioBuffer`] at exact song
/// frames. Its output depends only on the transport position, so seeking needs
/// no pre-roll.
pub struct VocalPlaybackKernel {
    node_id: NodeId,
    audio: Arc<VocalAudioBuffer>,
    content_id: u64,
    start_frame: u64,
    rate_matches: bool,
}

impl VocalPlaybackKernel {
    /// Plays `audio` from song frame zero.
    pub fn new(node_id: NodeId, audio: Arc<VocalAudioBuffer>) -> Self {
        Self {
            node_id,
            content_id: audio.content_id(),
            audio,
            start_frame: 0,
            rate_matches: true,
        }
    }

    /// Places the first frame of the buffer at `start_frame` of the song.
    pub fn with_start_frame(mut self, start_frame: u64) -> Self {
        self.start_frame = start_frame;
        self
    }

    pub fn audio(&self) -> &Arc<VocalAudioBuffer> {
        &self.audio
    }

    /// Digest of the samples played, for keys of caches fed by this kernel.
    pub fn content_id(&self) -> u64 {
        self.content_id
    }

    /// False after a `reset` to another rate; the kernel then renders silence.
    pub fn sample_rate_matches(&self) -> bool {
        self.rate_matches
    }
}

impl SnapshotBlob for VocalPlaybackKernel {
    fn snapshot_byte_len(&self) -> usize {
        SNAPSHOT_LEN
    }

    fn write_snapshot(&self, sample_rate: u32, dst: &mut [u8]) -> Result<usize, SnapshotError> {
        let dst = dst
            .get_mut(..SNAPSHOT_LEN)
            .ok_or(SnapshotError::BufferTooSmall {
                required_bytes: SNAPSHOT_LEN,
            })?;
        dst[..4].copy_from_slice(SNAPSHOT_MAGIC);
        dst[4..8].copy_from_slice(&sample_rate.to_le_bytes());
        dst[8..16].copy_from_slice(&self.content_id.to_le_bytes());
        dst[16..].copy_from_slice(&self.start_frame.to_le_bytes());
        Ok(SNAPSHOT_LEN)
    }

    fn read_snapshot(&mut self, sample_rate: u32, src: &[u8]) -> Result<(), SnapshotError> {
        let Some(src) = src
            .first_chunk::<SNAPSHOT_LEN>()
            .filter(|s| &s[..4] == SNAPSHOT_MAGIC)
        else {
            return Err(SnapshotError::InvalidMagicOrVersion);
        };
        let found = u32::from_le_bytes([src[4], src[5], src[6], src[7]]);
        if found != sample_rate {
            return Err(SnapshotError::SampleRateMismatch {
                expected: sample_rate,
                found,
            });
        }
        // There is no running state to restore, only identity to confirm.
        if src[8..16] != self.content_id.to_le_bytes()
            || src[16..] != self.start_frame.to_le_bytes()
        {
            return Err(SnapshotError::CorruptPayload);
        }
        Ok(())
    }
}

impl AudioKernel for VocalPlaybackKernel {
    fn node_id(&self) -> NodeId {
        self.node_id
    }

    fn horizon(&self) -> RenderHorizon {
        RenderHorizon::ExactFiniteHistory { frames: 0 }
    }

    fn reset(&mut self, sample_rate: u32) {
        self.rate_matches = sample_rate == self.audio.sample_rate;
    }

    fn process(
        &mut self,
        transport: TransportSlice,
        _events: &[GestureEvent],
        audio: &mut AudioBlock<'_>,
    ) -> ProcessStatus {
        let playing = self.rate_matches;
        let position =
            i64::try_from(i128::from(transport.start_frame) - i128::from(self.start_frame))
                .unwrap_or(i64::MAX);
        let mono = audio.outputs.len() == 1;
        for (channel, out) in audio.outputs.iter_mut().enumerate() {
            let frames = audio.frames.min(out.len());
            let out = &mut out[..frames];
            match channel {
                _ if !playing => out.fill(0.0),
                0 if mono => {
                    for (i, sample) in out.iter_mut().enumerate() {
                        let at = position.saturating_add(i as i64);
                        *sample = 0.5
                            * (VocalAudioBuffer::sample(&self.audio.left, at)
                                + VocalAudioBuffer::sample(&self.audio.right, at));
                    }
                }
                0 => copy_from(&self.audio.left, position, out),
                1 => copy_from(&self.audio.right, position, out),
                _ => out.fill(0.0),
            }
        }
        // Playback follows the transport alone, so it never reports silence.
        ProcessStatus::SOUNDING
    }
}

#[cfg(test)]
mod tests;
