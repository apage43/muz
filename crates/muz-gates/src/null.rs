//! A null comparison sums left, then right, in that order. The reference
//! digest has the same channel order. Only the two right channels need a
//! second pass, so keep them in an anonymous file until this run ends.
use super::*;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Seek, Write};
use std::path::PathBuf;

pub(super) struct Comparison {
    pub value: Result<f64, FrameCountMismatch>,
    pub digest: String,
}
impl Comparison {
    pub fn from_buffers(l: &[f32], r: &[f32], (a, b): (&[f32], &[f32])) -> Self {
        Self {
            value: stem_null_diff_db(l, r, a, b),
            digest: reference_digest(a, b),
        }
    }
}

pub(super) struct Null {
    path: PathBuf,
    reader: hound::WavReader<BufReader<File>>,
    frames: u64,
    right: BufWriter<File>,
    digest: Sha256,
    power: f64,
}

fn invalid(error: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
}
impl Null {
    pub fn open(path: &Path, rate: u32) -> io::Result<Self> {
        let reader = hound::WavReader::open(path).map_err(invalid)?;
        let spec = reader.spec();
        if spec.sample_rate != rate {
            return Err(invalid(format!(
                "reference sample rate is {} Hz, expected {rate} Hz",
                spec.sample_rate
            )));
        }
        if !matches!(spec.channels, 1 | 2) {
            return Err(invalid(format!(
                "reference has {} channels; expected mono (1) or stereo (2)",
                spec.channels
            )));
        }
        let mut digest = Sha256::new();
        digest.update(u64::from(reader.duration()).to_le_bytes());
        Ok(Self {
            path: path.to_owned(),
            reader,
            frames: 0,
            right: BufWriter::new(tempfile::tempfile()?),
            digest,
            power: 0.,
        })
    }
    pub fn restart(&mut self, rate: u32) -> io::Result<()> {
        *self = Self::open(&self.path, rate)?;
        Ok(())
    }
    pub fn append(&mut self, left: &[f32], right: &[f32]) -> io::Result<()> {
        let spec = self.reader.spec();
        let available = u64::from(self.reader.duration()).saturating_sub(self.frames);
        self.frames += left.len() as u64;
        let mut sample = || -> io::Result<f32> {
            match spec.sample_format {
                hound::SampleFormat::Float => self
                    .reader
                    .samples::<f32>()
                    .next()
                    .ok_or_else(|| invalid("short WAV"))?
                    .map_err(invalid),
                hound::SampleFormat::Int => self
                    .reader
                    .samples::<i32>()
                    .next()
                    .ok_or_else(|| invalid("short WAV"))?
                    .map(|v| v as f32 / (1u32 << (spec.bits_per_sample - 1)) as f32)
                    .map_err(invalid),
            }
        };
        for (&l, &r) in left.iter().zip(right).take(available as usize) {
            let a = sample()?;
            let b = if spec.channels == 2 { sample()? } else { a };
            self.power += (f64::from(l) - f64::from(a)).powi(2);
            self.digest.update(a.to_le_bytes());
            self.right.write_all(&r.to_le_bytes())?;
            self.right.write_all(&b.to_le_bytes())?;
        }
        Ok(())
    }
    pub fn finish(mut self) -> io::Result<Comparison> {
        let expected = u64::from(self.reader.duration());
        if self.frames != expected {
            return Ok(Comparison {
                value: Err(FrameCountMismatch {
                    rendered_frames: self.frames,
                    reference_frames: expected,
                }),
                digest: String::new(),
            });
        }
        self.digest.update(expected.to_le_bytes());
        self.right.rewind()?;
        let mut reader = BufReader::new(self.right.into_inner().map_err(|e| e.into_error())?);
        let mut block = [0u8; 8192];
        let mut remaining = expected;
        while remaining > 0 {
            let count = remaining.min(1024);
            let bytes = &mut block[..count as usize * 8];
            reader.read_exact(bytes)?;
            for [r, b] in bytes.as_chunks::<4>().0.as_chunks::<2>().0 {
                self.power +=
                    (f64::from(f32::from_le_bytes(*r)) - f64::from(f32::from_le_bytes(*b))).powi(2);
                self.digest.update(b);
            }
            remaining -= count;
        }
        Ok(Comparison {
            value: Ok(acoustic::residual_db(self.power, self.frames)),
            digest: format!("{:x}", self.digest.finalize()),
        })
    }
}
