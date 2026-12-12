//! `#![no_std]`, zero-allocation real-time execution contracts for `muz2`.
//!
//! By omitting both `std` and `alloc`, any attempt to introduce `Vec`, `Box`,
//! `String`, `anyhow::Error`, or OS mutexes into the audio callback graph fails
//! at compile time.

#![no_std]
#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicU64, Ordering};
use muz_types::{GestureEvent, NodeId, RenderHorizon, TransportSlice};

/// Planar audio block borrowed from pre-allocated engine arenas.
///
/// The channel layout is stereo: a host hands two output channels and up to
/// two main and two sidechain input channels (a recorded decision; nothing in
/// the engine produces another layout). `frames` is at most the host's block
/// size, which is a host setting, so kernels must accept any length.
///
/// There is no sample rate here: a kernel learns its rate from
/// [`AudioKernel::reset`] (or its constructor) and keeps it.
pub struct AudioBlock<'a> {
    pub inputs: &'a [&'a [f32]],
    pub sidechain: &'a [&'a [f32]],
    pub outputs: &'a mut [&'a mut [f32]],
    pub frames: usize,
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
///
/// `sample_rate` is not a second rate source: it is the rate the host expects
/// the snapshot to be taken or restored at, recorded in the snapshot header so
/// that state taken at one rate is never restored into a kernel running at
/// another ([`SnapshotError::SampleRateMismatch`]).
pub trait SnapshotBlob {
    fn snapshot_byte_len(&self) -> usize;
    fn write_snapshot(&self, sample_rate: u32, dst: &mut [u8]) -> Result<usize, SnapshotError>;
    fn read_snapshot(&mut self, sample_rate: u32, src: &[u8]) -> Result<(), SnapshotError>;
}

/// Whether a kernel's output can still sound without new input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tail {
    /// The block may hold sound, and later blocks may sound even with silent
    /// input and no events (voices ringing, a reverb or delay tail).
    Sounding,
    /// The block is silent, and so is every later block for as long as the
    /// inputs stay silent and no event arrives. Processing such a block would
    /// leave every piece of state that affects later output as it is, so the
    /// host may skip it. A kernel whose output depends on the transport
    /// position alone (playback of rendered audio) never reports this.
    Silent,
}

/// What a kernel reports about the block it just processed.
#[must_use]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcessStatus {
    pub tail: Tail,
    /// [`AudioKernel::latency_frames`] now returns a different value from
    /// the one it returned before this block. The host re-reads every
    /// kernel's latency and recompensates before its next block.
    pub latency_changed: bool,
}

impl ProcessStatus {
    pub const SOUNDING: Self = Self {
        tail: Tail::Sounding,
        latency_changed: false,
    };
    pub const SILENT: Self = Self {
        tail: Tail::Silent,
        latency_changed: false,
    };
    /// `SILENT` when `silent`, otherwise `SOUNDING`.
    pub const fn silent_if(silent: bool) -> Self {
        if silent { Self::SILENT } else { Self::SOUNDING }
    }
    /// The same status, also reporting a latency change when `changed`.
    pub const fn with_latency_change(self, changed: bool) -> Self {
        Self {
            tail: self.tail,
            latency_changed: self.latency_changed || changed,
        }
    }
}

/// Zero-allocation DSP node contract implemented by native synthesis/FX kernels
/// and real-time plugin adapters.
///
/// The sample rate has one source: [`Self::reset`] (and the constructor that
/// built the kernel). Hosts reset a kernel before processing at a new rate.
pub trait AudioKernel: SnapshotBlob + Send {
    fn node_id(&self) -> NodeId;
    /// Processing delay the host compensates for. A kernel whose latency
    /// changes while processing says so through
    /// [`ProcessStatus::latency_changed`]; after [`Self::reset`] or a
    /// change made outside `process` (a plugin restart) the host re-reads it
    /// unprompted.
    fn latency_frames(&self) -> u32 {
        0
    }
    fn horizon(&self) -> RenderHorizon;
    /// Clears all state and sets the rate every later block runs at.
    fn reset(&mut self, sample_rate: u32);
    fn process(
        &mut self,
        transport: TransportSlice,
        events: &[GestureEvent],
        audio: &mut AudioBlock<'_>,
    ) -> ProcessStatus;
}

/// Wait-free monotonic SPSC frame-ring cursor pair decoupling hardware audio callbacks
/// by 1 period from parallel worker graph completion (never spin-waiting in the callback).
pub struct PcmRingCursors {
    write_frames: AtomicU64,
    read_frames: AtomicU64,
    // Single sink writer. Even values count completed short periods twice.
    // The low bit marks a missing-frame update in progress.
    shortage_sequence: AtomicU64,
    missing_frames: AtomicU64,
    capacity_frames: u64,
}

impl PcmRingCursors {
    pub const fn new(capacity_frames: u64) -> Self {
        Self {
            write_frames: AtomicU64::new(0),
            read_frames: AtomicU64::new(0),
            shortage_sequence: AtomicU64::new(0),
            missing_frames: AtomicU64::new(0),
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

    /// Report the sink's actual observation. Never consult current occupancy
    /// here: the producer may already have refilled the ring, or a pop may
    /// precede commit_write for its block. Unpaced drains request only what
    /// they actually consumed.
    pub fn commit_read(&self, requested: u64, delivered: u64) -> u64 {
        self.read_frames.fetch_add(delivered, Ordering::Release);
        let missing = requested.saturating_sub(delivered);
        if missing != 0 {
            self.shortage_sequence.fetch_add(1, Ordering::SeqCst);
            self.missing_frames.fetch_add(missing, Ordering::SeqCst);
            self.shortage_sequence.fetch_add(1, Ordering::SeqCst);
        }
        missing
    }

    pub fn underrun_count(&self) -> u64 {
        self.shortage_sequence.load(Ordering::Acquire) / 2
    }

    /// One bounded read of (short periods, missing frames). A meter may
    /// keep its previous pair during an overlapping sink update.
    pub fn shortages(&self) -> Option<(u64, u64)> {
        let seq = self.shortage_sequence.load(Ordering::SeqCst);
        let frames = self.missing_frames.load(Ordering::SeqCst);
        (seq & 1 == 0 && self.shortage_sequence.load(Ordering::SeqCst) == seq)
            .then_some((seq / 2, frames))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm_ring_cursors_never_block_on_underrun() {
        let ring = PcmRingCursors::new(1024);
        ring.commit_write(256);
        // The next block arrives between the last pop and accounting.
        ring.commit_write(512);
        assert_eq!(ring.commit_read(512, 256), 256);
        assert_eq!(ring.available_to_read(), 512);
        assert_eq!(ring.shortages(), Some((1, 256)));
        assert_eq!(ring.commit_read(512, 512), 0);
        assert_eq!(ring.underrun_count(), 1);
        assert_eq!(ring.commit_read(128, 0), 128);
        assert_eq!(ring.shortages(), Some((2, 384)));
        // A pop before the corresponding producer cursor update.
        ring.commit_read(128, 128);
        ring.commit_write(128);
        assert_eq!(ring.available_to_read(), 0);
        assert_eq!(ring.shortages(), Some((2, 384)));
    }
}

mod snapshot;
pub use snapshot::{SnapshotReader, SnapshotWriter};
