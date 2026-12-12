//! Bounded content-addressed memoizer for the stereo output of opaque plugin
//! subgraphs.
//!
//! Stems use a bit-exact block container: per block and channel, either one
//! repeated sample, raw samples, or byte-packed differences of the IEEE-754 bit
//! patterns, whichever is smallest.

use crate::lru::{DiskLru, default_cache_dir, key_digest};
use std::io;
use std::path::{Path, PathBuf};

pub const DEFAULT_STEM_CACHE_BYTES: u64 = 4 << 30;
const EXTENSION: &str = "mzstem";
const MAGIC: &[u8; 8] = b"MZSTEM01";
const BLOCK_FRAMES: usize = 4096;
const CONSTANT: u8 = 0;
const PACKED: u8 = 1;
const RAW: u8 = 2;

/// `(left, right)`.
pub type StereoStem = muz_graph::StereoBuffer;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct StemKey {
    pub plugin_bundle_id: String,
    pub input_digest: u64,
    pub sample_rate: u32,
    pub frames: usize,
}

impl StemKey {
    pub fn digest(&self) -> String {
        key_digest(&[
            b"mz-stem-1",
            self.plugin_bundle_id.as_bytes(),
            &self.input_digest.to_le_bytes(),
            &self.sample_rate.to_le_bytes(),
            &(self.frames as u64).to_le_bytes(),
        ])
    }
}

#[derive(Debug)]
pub enum StemCacheError<E = std::convert::Infallible> {
    NoCacheDir,
    Io(io::Error),
    /// A stem's channel lengths differ from the key's frame count.
    FrameMismatch {
        expected: usize,
        left: usize,
        right: usize,
    },
    Render(E),
}

impl<E: std::fmt::Debug> std::fmt::Display for StemCacheError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoCacheDir => f.write_str("no stem cache directory available"),
            Self::Io(e) => write!(f, "stem cache I/O error: {e}"),
            Self::FrameMismatch {
                expected,
                left,
                right,
            } => write!(
                f,
                "stem frame count mismatch: expected {expected}, found left {left} and right {right}"
            ),
            Self::Render(e) => write!(f, "stem render failed: {e:?}"),
        }
    }
}

impl<E: std::fmt::Debug> std::error::Error for StemCacheError<E> {}

/// Outcome of `StemCache::get_or_render`.
#[derive(Debug)]
pub struct StemRender {
    pub stem: StereoStem,
    pub cache_hit: bool,
    /// Whether the stem is now on disk. A render is returned even if storing it
    /// failed or it exceeds the budget.
    pub stored: bool,
    pub store_error: Option<io::ErrorKind>,
}

#[derive(Debug)]
pub struct StemCache {
    lru: DiskLru,
}

fn check_frames<E>(key: &StemKey, stem: &StereoStem) -> Result<(), StemCacheError<E>> {
    if stem.0.len() == key.frames && stem.1.len() == key.frames {
        Ok(())
    } else {
        Err(StemCacheError::FrameMismatch {
            expected: key.frames,
            left: stem.0.len(),
            right: stem.1.len(),
        })
    }
}

impl StemCache {
    pub fn new(root: impl Into<PathBuf>, max_bytes: u64) -> io::Result<Self> {
        Ok(Self {
            lru: DiskLru::open(root.into(), max_bytes, EXTENSION)?,
        })
    }

    /// Opens `$XDG_CACHE_HOME/mz/stems`.
    pub fn open_default(max_bytes: u64) -> Result<Self, StemCacheError> {
        let root = default_cache_dir("stems").ok_or(StemCacheError::NoCacheDir)?;
        Self::new(root, max_bytes).map_err(StemCacheError::Io)
    }

    pub fn root(&self) -> &Path {
        self.lru.root()
    }

    pub fn max_bytes(&self) -> u64 {
        self.lru.max_bytes()
    }

    pub fn total_bytes(&self) -> io::Result<u64> {
        self.lru.total_bytes()
    }

    /// A candidate on disk is not a hit until the checksum, frame count
    /// and container have been verified.
    pub fn has_candidate(&self, key: &StemKey) -> bool {
        self.root()
            .join(format!("{}.{}", key.digest(), EXTENSION))
            .is_file()
    }

    /// Looks up a stem and marks it recently used.
    pub fn get(&self, key: &StemKey) -> io::Result<Option<StereoStem>> {
        let digest = key.digest();
        let Some(entry) = self.lru.get(&digest)? else {
            return Ok(None);
        };
        let stem = decode(&entry.data, key.sample_rate, key.frames);
        if stem.is_none() {
            self.lru.remove(&digest)?;
        }
        Ok(stem)
    }

    /// Stores a stem; `false` means it exceeds the whole budget.
    pub fn put(&self, key: &StemKey, stem: &StereoStem) -> Result<bool, StemCacheError> {
        check_frames(key, stem)?;
        self.lru
            .put(&key.digest(), &encode(stem, key.sample_rate), "stem")
            .map(|path| path.is_some())
            .map_err(StemCacheError::Io)
    }

    /// Returns the cached stem, or renders and stores it. `fresh` skips the
    /// lookup and overwrites the entry.
    pub fn get_or_render<E>(
        &self,
        key: &StemKey,
        fresh: bool,
        render_fn: impl FnOnce() -> Result<StereoStem, E>,
    ) -> Result<StemRender, StemCacheError<E>> {
        // An unreadable entry is only a miss.
        if !fresh && let Ok(Some(stem)) = self.get(key) {
            return Ok(StemRender {
                stem,
                cache_hit: true,
                stored: true,
                store_error: None,
            });
        }
        let stem = render_fn().map_err(StemCacheError::Render)?;
        check_frames(key, &stem)?;
        let stored = self
            .lru
            .put(&key.digest(), &encode(&stem, key.sample_rate), "stem");
        Ok(StemRender {
            stem,
            cache_hit: false,
            stored: matches!(stored, Ok(Some(_))),
            store_error: stored.err().map(|e| e.kind()),
        })
    }
}

fn pack(samples: &[f32], out: &mut Vec<u8>) {
    let mut previous = 0_u32;
    for pair in samples.chunks(2) {
        let control = out.len();
        out.push(0);
        for (slot, sample) in pair.iter().enumerate() {
            let bits = sample.to_bits();
            let delta = bits.wrapping_sub(previous) as i32;
            previous = bits;
            let zigzag = ((delta << 1) ^ (delta >> 31)) as u32;
            let len = 4 - zigzag.leading_zeros() as usize / 8;
            out[control] |= (len as u8) << (4 * slot);
            out.extend_from_slice(&zigzag.to_le_bytes()[..len]);
        }
    }
}

fn encode(stem: &StereoStem, sample_rate: u32) -> Vec<u8> {
    let frames = stem.0.len();
    let mut out = Vec::with_capacity(24 + frames * 8);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(frames as u64).to_le_bytes());
    let mut packed = Vec::new();
    for (left, right) in stem.0.chunks(BLOCK_FRAMES).zip(stem.1.chunks(BLOCK_FRAMES)) {
        for channel in [left, right] {
            if channel.iter().all(|s| s.to_bits() == channel[0].to_bits()) {
                out.push(CONSTANT);
                out.extend_from_slice(&channel[0].to_le_bytes());
                continue;
            }
            packed.clear();
            pack(channel, &mut packed);
            if packed.len() + 4 < channel.len() * 4 {
                out.push(PACKED);
                out.extend_from_slice(&(packed.len() as u32).to_le_bytes());
                out.extend_from_slice(&packed);
            } else {
                out.push(RAW);
                for sample in channel {
                    out.extend_from_slice(&sample.to_le_bytes());
                }
            }
        }
    }
    out
}

fn take<'a>(input: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
    let (head, tail) = input.split_at_checked(n)?;
    *input = tail;
    Some(head)
}

fn word(input: &mut &[u8]) -> Option<[u8; 4]> {
    take(input, 4)?.try_into().ok()
}

fn unpack(mut input: &[u8], frames: usize, out: &mut Vec<f32>) -> Option<()> {
    let mut previous = 0_u32;
    let mut remaining = frames;
    while remaining > 0 {
        let control = take(&mut input, 1)?[0];
        for slot in 0..remaining.min(2) {
            let len = usize::from((control >> (4 * slot)) & 0xf);
            let mut bytes = [0; 4];
            bytes
                .get_mut(..len)?
                .copy_from_slice(take(&mut input, len)?);
            let zigzag = u32::from_le_bytes(bytes);
            let delta = (zigzag >> 1) ^ (zigzag & 1).wrapping_neg();
            previous = previous.wrapping_add(delta);
            out.push(f32::from_bits(previous));
        }
        remaining -= remaining.min(2);
    }
    input.is_empty().then_some(())
}

fn decode(mut input: &[u8], sample_rate: u32, frames: usize) -> Option<StereoStem> {
    if take(&mut input, 8)? != MAGIC
        || u32::from_le_bytes(word(&mut input)?) != sample_rate
        || u64::from_le_bytes(take(&mut input, 8)?.try_into().ok()?) != frames as u64
    {
        return None;
    }
    // Capacity grows with the blocks actually present.
    let mut stem: StereoStem = (Vec::new(), Vec::new());
    let mut done = 0;
    while done < frames {
        let n = (frames - done).min(BLOCK_FRAMES);
        for channel in [&mut stem.0, &mut stem.1] {
            match take(&mut input, 1)?[0] {
                CONSTANT => {
                    let sample = f32::from_le_bytes(word(&mut input)?);
                    channel.resize(done + n, sample);
                }
                PACKED => {
                    let len = u32::from_le_bytes(word(&mut input)?) as usize;
                    unpack(take(&mut input, len)?, n, channel)?;
                }
                RAW => channel.extend(
                    take(&mut input, n * 4)?
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|&b| f32::from_le_bytes(b)),
                ),
                _ => return None,
            }
        }
        done += n;
    }
    input.is_empty().then_some(stem)
}

#[cfg(test)]
mod tests;
