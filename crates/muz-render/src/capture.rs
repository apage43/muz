//! Where a render's track stems, bus outputs and node captures go: into
//! memory ([`MemoryCaptures`]) or, as they are rendered, into audio files
//! ([`CaptureFiles`]), so a long many-track render never holds every stem.

use muz_graph::StereoBuffer;
use muz_kernels::WavpackWriter;
use muz_types::NodeId;
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

/// One captured output of a render.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Capture {
    /// Kept master frames, when the sink opts into streaming the mix.
    Master,
    /// A track stem, by track id.
    Stem(String),
    /// A bus output, by bus id.
    Bus(String),
    /// A node's output.
    Node(NodeId),
}

impl std::fmt::Display for Capture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Master => f.write_str("master"),
            Self::Stem(track) => write!(f, "stem `{track}`"),
            Self::Bus(bus) => write!(f, "bus `{bus}`"),
            Self::Node(node) => write!(f, "node {}", node.0),
        }
    }
}

/// Receives a render's captures while it renders, a stretch of at most
/// 65 536 frames at a time, in timeline order.
pub trait CaptureSink {
    /// Receive the master through append, leaving RenderOutput.master empty.
    fn streams_master(&self) -> bool {
        false
    }

    /// Discards everything received so far: the render starts over (a
    /// hosted plugin changed its latency or asked to be restarted).
    fn restart(&mut self) -> io::Result<()>;
    /// Appends `left` and `right` (of equal length) to `capture`. An error
    /// stops the render with [`crate::RenderError::Capture`].
    fn append(&mut self, capture: &Capture, left: &[f32], right: &[f32]) -> io::Result<()>;
}

/// Collects every capture in memory.
#[derive(Debug, Default)]
pub struct MemoryCaptures {
    pub stems: BTreeMap<String, StereoBuffer>,
    pub buses: BTreeMap<String, StereoBuffer>,
    pub nodes: BTreeMap<NodeId, StereoBuffer>,
}

impl CaptureSink for MemoryCaptures {
    fn restart(&mut self) -> io::Result<()> {
        *self = Self::default();
        Ok(())
    }
    fn append(&mut self, capture: &Capture, left: &[f32], right: &[f32]) -> io::Result<()> {
        let buffer = match capture {
            Capture::Master => return Err(io::Error::other("master is retained by the render")),
            Capture::Stem(track) => self.stems.entry(track.clone()).or_default(),
            Capture::Bus(bus) => self.buses.entry(bus.clone()).or_default(),
            Capture::Node(node) => self.nodes.entry(*node).or_default(),
        };
        buffer.0.extend_from_slice(left);
        buffer.1.extend_from_slice(right);
        Ok(())
    }
}

/// How samples are stored in a WAV file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SampleFormat {
    /// 16-bit integer, with deterministic triangular dither.
    Int16,
    /// 24-bit integer, rounded.
    Int24,
    /// 32-bit float: every value kept, above full scale included.
    #[default]
    Float32,
}

impl SampleFormat {
    pub fn bits(self) -> u16 {
        match self {
            Self::Int16 => 16,
            Self::Int24 => 24,
            Self::Float32 => 32,
        }
    }
}

/// A kind of stereo audio file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioFileKind {
    Wav(SampleFormat),
    /// The lossless 32-bit float framing `muz_kernels::write_wavpack_stereo`
    /// writes.
    Wavpack,
}

/// A stereo audio file written as the audio arrives, under a temporary name
/// beside `path` until [`Self::finish`] renames it into place. A writer
/// dropped without finishing removes its temporary file.
pub struct AudioFileWriter {
    path: PathBuf,
    temp: PathBuf,
    output: Option<Output>,
    format: SampleFormat,
    clipped: u64,
    dither: u64,
}

enum Output {
    Wav(hound::WavWriter<io::BufWriter<std::fs::File>>),
    Wavpack(WavpackWriter),
}

fn hound_error(error: hound::Error) -> io::Error {
    match error {
        hound::Error::IoError(error) => error,
        other => io::Error::other(other),
    }
}

impl AudioFileWriter {
    pub fn create(path: &Path, kind: AudioFileKind, sample_rate: u32) -> io::Result<Self> {
        let mut temp = path.as_os_str().to_owned();
        temp.push(".partial");
        let temp = PathBuf::from(temp);
        let (output, format) = match kind {
            AudioFileKind::Wav(format) => {
                let spec = hound::WavSpec {
                    channels: 2,
                    sample_rate,
                    bits_per_sample: format.bits(),
                    sample_format: match format {
                        SampleFormat::Float32 => hound::SampleFormat::Float,
                        _ => hound::SampleFormat::Int,
                    },
                };
                let writer = hound::WavWriter::create(&temp, spec).map_err(hound_error)?;
                (Output::Wav(writer), format)
            }
            AudioFileKind::Wavpack => (
                Output::Wavpack(WavpackWriter::create(&temp, sample_rate)?),
                SampleFormat::Float32,
            ),
        };
        Ok(Self {
            path: path.to_owned(),
            temp,
            output: Some(output),
            format,
            clipped: 0,
            dither: 0x9e37_79b9_7f4a_7c15,
        })
    }

    /// The file this writer finishes into.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Appends `left` and `right`, which must be of equal length.
    pub fn write(&mut self, left: &[f32], right: &[f32]) -> io::Result<()> {
        if left.len() != right.len() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        match self.output.as_mut() {
            Some(Output::Wavpack(writer)) => writer.write(left, right),
            Some(Output::Wav(writer)) => {
                for (&l, &r) in left.iter().zip(right) {
                    for x in [l, r] {
                        match self.format {
                            SampleFormat::Float32 => writer.write_sample(x),
                            SampleFormat::Int16 => {
                                let dither = triangular(&mut self.dither);
                                let (v, clipped) = quantize(x, 32_768.0, dither);
                                self.clipped += u64::from(clipped);
                                writer.write_sample(v as i16)
                            }
                            SampleFormat::Int24 => {
                                let (v, clipped) = quantize(x, 8_388_608.0, 0.0);
                                self.clipped += u64::from(clipped);
                                writer.write_sample(v)
                            }
                        }
                        .map_err(hound_error)?;
                    }
                }
                Ok(())
            }
            None => Err(io::ErrorKind::BrokenPipe.into()),
        }
    }

    /// Samples beyond full scale (above 1.0 in magnitude) stored at full
    /// scale by an integer format.
    pub fn clipped(&self) -> u64 {
        self.clipped
    }

    /// Completes the file and renames it into place; returns the number of
    /// clipped samples.
    pub fn finish(mut self) -> io::Result<u64> {
        match self.output.take() {
            Some(Output::Wav(writer)) => writer.finalize().map_err(hound_error)?,
            Some(Output::Wavpack(writer)) => writer.finish()?,
            None => return Err(io::ErrorKind::BrokenPipe.into()),
        }
        std::fs::rename(&self.temp, &self.path)?;
        Ok(self.clipped)
    }
}

impl Drop for AudioFileWriter {
    fn drop(&mut self) {
        if self.output.take().is_some() {
            let _ = std::fs::remove_file(&self.temp);
        }
    }
}

/// `x` scaled by `full` (2^(bits-1), as readers divide) with `dither` steps
/// added and rounded, clamped to the integer range; and whether `x` was
/// beyond full scale. Full scale itself stores as the largest value, one step
/// below it.
fn quantize(x: f32, full: f64, dither: f64) -> (i32, bool) {
    let v = (f64::from(x) * full + dither).round();
    (v.clamp(-full, full - 1.0) as i32, x.abs() > 1.0)
}

/// Triangular dither in -1..1 LSB from a fixed-seed generator, so a render
/// writes the same file every time.
fn triangular(state: &mut u64) -> f64 {
    let mut next = || {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        (*state >> 11) as f64 / (1u64 << 53) as f64
    };
    next() - next()
}

/// Writes a whole stereo buffer to `path`; returns the clipped samples.
pub fn write_audio_file(
    path: &Path,
    kind: AudioFileKind,
    sample_rate: u32,
    left: &[f32],
    right: &[f32],
) -> io::Result<u64> {
    let mut writer = AudioFileWriter::create(path, kind, sample_rate)?;
    writer.write(left, right)?;
    writer.finish()
}

/// Streams captures into audio files: each capture with a target goes to
/// its file(s) as it is rendered; captures without one are dropped.
pub struct CaptureFiles {
    targets: BTreeMap<Capture, Vec<(PathBuf, AudioFileKind)>>,
    sample_rate: u32,
    open: BTreeMap<Capture, Vec<AudioFileWriter>>,
}

/// A file [`CaptureFiles`] finished.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WrittenFile {
    pub capture: Capture,
    pub path: PathBuf,
    pub frames: u64,
    /// Samples beyond an integer format's full scale.
    pub clipped: u64,
}

impl CaptureFiles {
    pub fn new(sample_rate: u32) -> Self {
        Self {
            targets: BTreeMap::new(),
            sample_rate,
            open: BTreeMap::new(),
        }
    }

    /// Writes `capture` to `path` as `kind` (a capture may have several files).
    pub fn target(&mut self, capture: Capture, path: PathBuf, kind: AudioFileKind) {
        self.targets.entry(capture).or_default().push((path, kind));
    }

    /// Completes every file and renames it into place. A capture that
    /// received no audio gets an empty file. Dropping a `CaptureFiles`
    /// without finishing removes its temporary files.
    pub fn finish(mut self) -> io::Result<Vec<WrittenFile>> {
        let mut written = Vec::new();
        let targets = std::mem::take(&mut self.targets);
        for (capture, files) in &targets {
            if !self.open.contains_key(capture) {
                self.open_files(capture, files)?;
            }
        }
        for (capture, writers) in std::mem::take(&mut self.open) {
            for writer in writers {
                let path = writer.path().to_owned();
                let frames = frames_of(&writer);
                let clipped = writer.finish()?;
                written.push(WrittenFile {
                    capture: capture.clone(),
                    path,
                    frames,
                    clipped,
                });
            }
        }
        Ok(written)
    }

    fn open_files(
        &mut self,
        capture: &Capture,
        files: &[(PathBuf, AudioFileKind)],
    ) -> io::Result<()> {
        let writers = files
            .iter()
            .map(|(path, kind)| AudioFileWriter::create(path, *kind, self.sample_rate))
            .collect::<io::Result<Vec<_>>>()?;
        self.open.insert(capture.clone(), writers);
        Ok(())
    }
}

fn frames_of(writer: &AudioFileWriter) -> u64 {
    match &writer.output {
        Some(Output::Wav(w)) => u64::from(w.len()) / 2,
        Some(Output::Wavpack(w)) => w.frames(),
        None => 0,
    }
}

impl CaptureSink for CaptureFiles {
    fn streams_master(&self) -> bool {
        self.targets.contains_key(&Capture::Master)
    }
    fn restart(&mut self) -> io::Result<()> {
        // Dropping the writers removes their temporary files.
        self.open.clear();
        Ok(())
    }
    fn append(&mut self, capture: &Capture, left: &[f32], right: &[f32]) -> io::Result<()> {
        if !self.open.contains_key(capture) {
            let Some(files) = self.targets.get(capture).cloned() else {
                return Ok(());
            };
            self.open_files(capture, &files)?;
        }
        for writer in self.open.get_mut(capture).into_iter().flatten() {
            writer.write(left, right)?;
        }
        Ok(())
    }
}
