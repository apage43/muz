//! `#![no_std]`, zero-allocation real-time execution contracts for `muz2`.
//!
//! By omitting both `std` and `alloc`, any attempt to introduce `Vec`, `Box`,
//! `String`, `anyhow::Error`, or OS mutexes into the audio callback graph fails
//! at compile time.

#![no_std]
#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicU64, Ordering};
use muz_types::{GestureEvent, NodeId, RenderHorizon, TransportSlice};

/// Stereo or multi-channel planar audio block borrowed from pre-allocated engine arenas.
pub struct AudioBlock<'a> {
    pub inputs: &'a [&'a [f32]],
    pub sidechain: &'a [&'a [f32]],
    pub outputs: &'a mut [&'a mut [f32]],
    pub frames: usize,
    pub sample_rate: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotError {
    UnsupportedByKernel,
    BufferTooSmall { required_bytes: usize },
    InvalidMagicOrVersion,
    SampleRateMismatch { expected: u32, found: u32 },
    CorruptPayload,
}

/// Flat byte-arena snapshot interface backing `RenderHorizon::ExactCheckpoint`
/// without `Rc` graphs or per-voice heap allocations.
pub trait SnapshotBlob {
    fn snapshot_byte_len(&self) -> usize;
    fn write_snapshot(&self, sample_rate: u32, dst: &mut [u8]) -> Result<usize, SnapshotError>;
    fn read_snapshot(&mut self, sample_rate: u32, src: &[u8]) -> Result<(), SnapshotError>;
}

/// Zero-allocation DSP node contract implemented by native synthesis/FX kernels
/// and real-time plugin adapters.
pub trait AudioKernel: SnapshotBlob + Send {
    fn node_id(&self) -> NodeId;
    fn latency_frames(&self) -> u32 {
        0
    }
    fn horizon(&self) -> RenderHorizon;
    fn reset(&mut self, sample_rate: u32);
    fn process(
        &mut self,
        transport: TransportSlice,
        events: &[GestureEvent],
        audio: &mut AudioBlock<'_>,
    );
}

/// Fixed-capacity stack/arena bitmask for strip crossfades (`FadeMask<4>` = 256 strips,
/// `FadeMask<8>` = 512 strips), eliminating v1's `1_u32 << index` / `1_u16 << (index + 1)`
/// bitshift overflows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FadeMask<const WORDS: usize = 4> {
    words: [u64; WORDS],
}

impl<const WORDS: usize> Default for FadeMask<WORDS> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const WORDS: usize> FadeMask<WORDS> {
    pub const fn new() -> Self {
        Self { words: [0; WORDS] }
    }

    pub const fn capacity(&self) -> usize {
        WORDS * 64
    }

    pub fn clear(&mut self) {
        self.words.fill(0);
    }

    pub fn set(&mut self, index: usize) -> bool {
        let word = index / 64;
        if let Some(slot) = self.words.get_mut(word) {
            *slot |= 1_u64 << (index % 64);
            true
        } else {
            false
        }
    }

    pub fn test(&self, index: usize) -> bool {
        let word = index / 64;
        self.words
            .get(word)
            .is_some_and(|w| (*w & (1_u64 << (index % 64))) != 0)
    }
}

/// Wait-free monotonic SPSC frame-ring cursor pair decoupling hardware audio callbacks
/// by 1 period from parallel worker graph completion (never spin-waiting in the callback).
pub struct PcmRingCursors {
    write_frames: AtomicU64,
    read_frames: AtomicU64,
    underruns: AtomicU64,
    capacity_frames: u64,
}

impl PcmRingCursors {
    pub const fn new(capacity_frames: u64) -> Self {
        Self {
            write_frames: AtomicU64::new(0),
            read_frames: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
            capacity_frames,
        }
    }

    pub fn available_to_read(&self) -> u64 {
        let w = self.write_frames.load(Ordering::Acquire);
        let r = self.read_frames.load(Ordering::Relaxed);
        w.saturating_sub(r)
    }

    pub fn available_to_write(&self) -> u64 {
        let used = self.available_to_read();
        self.capacity_frames.saturating_sub(used)
    }

    pub fn commit_write(&self, frames: u64) {
        self.write_frames.fetch_add(frames, Ordering::Release);
    }

    pub fn commit_read(&self, requested_frames: u64) -> u64 {
        let avail = self.available_to_read();
        if avail < requested_frames {
            self.underruns.fetch_add(1, Ordering::Relaxed);
            self.read_frames.fetch_add(avail, Ordering::Release);
            avail
        } else {
            self.read_frames
                .fetch_add(requested_frames, Ordering::Release);
            requested_frames
        }
    }

    pub fn underrun_count(&self) -> u64 {
        self.underruns.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fade_mask_handles_96_and_255_strips_without_overflow() {
        let mut mask: FadeMask<4> = FadeMask::new();
        assert!(mask.set(0));
        assert!(mask.set(31));
        assert!(mask.set(32));
        assert!(mask.set(95));
        assert!(mask.set(255));
        assert!(!mask.set(256));

        assert!(mask.test(0));
        assert!(mask.test(32));
        assert!(mask.test(95));
        assert!(mask.test(255));
        assert!(!mask.test(94));
    }

    #[test]
    fn pcm_ring_cursors_never_block_on_underrun() {
        let ring = PcmRingCursors::new(1024);
        ring.commit_write(256);
        assert_eq!(ring.commit_read(512), 256);
        assert_eq!(ring.underrun_count(), 1);
    }
}

mod snapshot;
pub use snapshot::{SnapshotReader, SnapshotWriter};

pub fn apply_strip_crossfade<const WORDS: usize>(
    audio: &mut AudioBlock<'_>,
    strip: usize,
    mask: &FadeMask<WORDS>,
    fade_in: bool,
) {
    if !mask.test(strip) {
        return;
    }
    for channel in &mut *audio.outputs {
        for (i, sample) in channel[..audio.frames].iter_mut().enumerate() {
            let t = if audio.frames == 1 {
                1.0
            } else {
                i as f32 / (audio.frames - 1) as f32
            };
            *sample *= if fade_in { t } else { 1.0 - t };
        }
    }
}
