use std::{
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
};
pub(crate) type Stereo = (u32, Vec<f32>, Vec<f32>);
pub(crate) fn resolve(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.into();
    }
    let base = std::env::var_os("XDG_DATA_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|s| PathBuf::from(s).join(".local/share")))
        .unwrap_or_default();
    base.join("mz/packs").join(path)
}
fn split<E: std::error::Error + Send + Sync + 'static>(
    rate: u32,
    channels: u32,
    samples: impl Iterator<Item = Result<f32, E>>,
) -> io::Result<Stereo> {
    if rate == 0 || !(1..=2).contains(&channels) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut samples = samples.map(|s| s.map_err(io::Error::other));
    let frames = samples.size_hint().0 / channels as usize;
    let (mut l, mut r) = (Vec::with_capacity(frames), Vec::with_capacity(frames));
    while let Some(v) = samples.next() {
        let v = v?;
        l.push(v);
        r.push(if channels == 1 {
            v
        } else {
            samples.next().ok_or(io::ErrorKind::UnexpectedEof)??
        });
    }
    Ok((rate, l, r))
}
/// [`split`] over little-endian samples of `N` bytes. One copy per format keeps the
/// format out of the loop over the samples.
fn split_pcm<const N: usize>(
    rate: u32,
    channels: u32,
    data: &[u8],
    convert: impl Fn([u8; N]) -> f32,
) -> io::Result<Stereo> {
    let samples = data.as_chunks::<N>().0.iter();
    let samples = samples.map(|&bytes| Ok::<_, io::Error>(convert(bytes)));
    split(rate, channels, samples)
}
#[derive(Default, Clone, Copy)]
pub(crate) struct SampleMetadata {
    pub root: Option<u8>,
    pub loops: Option<(usize, usize)>, // Inclusive WAV endpoints.
}
pub(crate) struct Recording {
    pub stereo: Stereo,
    pub channels: u16,
    pub meta: SampleMetadata,
}
fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}
fn word(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes(b[i..i + 2].try_into().unwrap())
}
fn dword(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i + 4].try_into().unwrap())
}
fn decode_wav(mut input: impl Read) -> io::Result<Recording> {
    let mut bytes = Vec::new();
    input.read_to_end(&mut bytes)?;
    if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(invalid());
    }
    let end = (dword(&bytes, 4) as usize)
        .checked_add(8)
        .ok_or_else(invalid)?;
    let riff = bytes.get(12..end).ok_or_else(invalid)?;
    let mut chunks = riff;
    let (mut format, mut data) = (None, None);
    let mut meta = SampleMetadata::default();
    while !chunks.is_empty() {
        if chunks.len() < 8 {
            return Err(invalid());
        }
        let n = dword(chunks, 4) as usize;
        let payload = chunks
            .get(8..)
            .and_then(|x| x.get(..n))
            .ok_or_else(invalid)?;
        match &chunks[..4] {
            b"fmt " => {
                if format.replace(payload).is_some() {
                    return Err(invalid());
                }
            }
            b"data" => {
                if data.replace(payload).is_some() {
                    return Err(invalid());
                }
            }
            b"smpl" if n >= 36 => {
                meta.root = u8::try_from(dword(payload, 12)).ok().filter(|k| *k <= 127);
                if dword(payload, 28) > 0 {
                    if n < 60 || dword(payload, 40) != 0 {
                        return Err(invalid());
                    }
                    meta.loops = Some((dword(payload, 44) as usize, dword(payload, 48) as usize));
                }
            }
            _ => {}
        }
        let tail = &chunks[8 + n..];
        chunks = if n % 2 == 1 && !tail.is_empty() {
            &tail[1..]
        } else {
            tail
        };
    }
    let f = format.filter(|f| f.len() >= 16).ok_or_else(invalid)?;
    let channels = word(f, 2);
    let rate = dword(f, 4);
    let bits = word(f, 14);
    let mut kind = word(f, 0);
    if kind == 0xfffe {
        if f.len() < 40
            || word(f, 16) < 22
            || f[26..40] != [0, 0, 0, 0, 16, 0, 128, 0, 0, 170, 0, 56, 155, 113]
        {
            return Err(invalid());
        }
        kind = word(f, 24);
    }
    if !matches!((kind, bits), (1, 8 | 16 | 24 | 32) | (3, 32))
        || !(1..=2).contains(&channels)
        || rate == 0
    {
        return Err(invalid());
    }
    let width = (bits / 8) as usize;
    let align = width * channels as usize;
    if word(f, 12) as usize != align {
        return Err(invalid());
    }
    let mut data = data.ok_or_else(invalid)?;
    if data.len() % align != 0 {
        if bits == 24 && channels == 1 && data.len() % 6 == 4 && data.last() == Some(&0) {
            data = &data[..data.len() - 1]
        } else {
            return Err(invalid());
        }
    }
    let channels_u32 = channels.into();
    let stereo = match (kind, width) {
        (3, _) => split_pcm(rate, channels_u32, data, f32::from_le_bytes),
        (_, 1) => split_pcm(rate, channels_u32, data, |[x]| (x as f32 - 128.) / 128.),
        (_, 2) => split_pcm(rate, channels_u32, data, |x| {
            i16::from_le_bytes(x) as f32 / 32768.
        }),
        (_, 3) => split_pcm(rate, channels_u32, data, |[a, b, c]| {
            i32::from_le_bytes([0, a, b, c]) as f32 / 2147483648.
        }),
        _ => split_pcm(rate, channels_u32, data, |x| {
            i32::from_le_bytes(x) as f32 / 2147483648.
        }),
    }?;
    Ok(Recording {
        stereo,
        channels,
        meta,
    })
}
pub(crate) fn wav(input: impl Read) -> io::Result<Stereo> {
    Ok(decode_wav(input)?.stereo)
}
/// Most threads used to read the files of one instrument.
const MAX_FILE_THREADS: usize = 12;

/// `read` of each of `files`, in order, on several threads: decoding is nearly all the
/// time it takes to build a sampler, and a multisampled instrument has hundreds of files.
pub(crate) fn map_files<T: Sync, R: Send>(files: &[T], read: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let workers = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(MAX_FILE_THREADS)
        .min(files.len());
    if workers < 2 {
        return files.iter().map(read).collect();
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let work = || {
        let mut output = Vec::new();
        loop {
            let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let Some(file) = files.get(i) else { break };
            output.push((i, read(file)));
        }
        output
    };
    let mut output = std::thread::scope(|scope| {
        let jobs: Vec<_> = (1..workers)
            .map_while(|_| std::thread::Builder::new().spawn_scoped(scope, work).ok())
            .collect();
        let mut output = work();
        for job in jobs {
            output.extend(job.join().unwrap());
        }
        output
    });
    output.sort_unstable_by_key(|(i, _)| *i);
    output.into_iter().map(|(_, v)| v).collect()
}

pub(crate) fn load(path: &Path) -> io::Result<Stereo> {
    Ok(decode(path)?.stereo)
}
pub(crate) fn decode(path: &Path) -> io::Result<Recording> {
    match path
        .extension()
        .and_then(|x| x.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "wav" => decode_wav(File::open(path)?),
        "wv" => Ok(Recording {
            stereo: crate::read_wavpack_stereo(path)?,
            channels: 2,
            meta: Default::default(),
        }),
        "flac" => {
            let mut reader = claxon::FlacReader::open(path).map_err(io::Error::other)?;
            let info = reader.streaminfo();
            let scale = 2f32.powi(1 - info.bits_per_sample as i32);
            let stereo = split(
                info.sample_rate,
                info.channels,
                reader.samples().map(|s| s.map(|v| v as f32 * scale)),
            )?;
            Ok(Recording {
                stereo,
                channels: info.channels as u16,
                meta: Default::default(),
            })
        }
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}

/// Loop wrapping for wide interpolation kernels. Taps at or past `end` wrap back into the loop
/// when `above` is set; taps before `start` wrap to the loop end when `below` is set (that is,
/// once playback has actually wrapped, so first-pass reads still see the pre-loop history).
#[derive(Clone, Copy, Debug)]
pub(crate) struct LoopWrap {
    pub start: f64,
    pub end: f64,
    pub below: bool,
    pub above: bool,
}

impl LoopWrap {
    /// The wrapping `interpolate` applies to its four taps when given loop bounds.
    pub fn both(start: f64, end: f64) -> Self {
        Self {
            start,
            end,
            below: true,
            above: true,
        }
    }
    fn tap(&self, n: isize) -> isize {
        let x = n as f64;
        if (x < self.start && self.below) || (x >= self.end && self.above) {
            (self.start + (x - self.start).rem_euclid(self.end - self.start)).floor() as isize
        } else {
            n
        }
    }
}

/// Catmull-Rom interpolation, with independently wrapped loop taps.
pub(crate) fn interpolate(
    pos: f64,
    len: usize,
    loops: Option<(f64, f64)>,
    frame: impl Fn(usize) -> [f32; 2],
) -> [f32; 2] {
    let i = pos.floor() as isize;
    let f = pos.fract() as f32;
    if f == 0. {
        return frame(i as usize);
    }
    let taps = [i - 1, i, i + 1, i + 2].map(|n| {
        let wrapped = loops.map_or(n, |(a, b)| LoopWrap::both(a, b).tap(n));
        frame(wrapped.clamp(0, len as isize - 1) as usize)
    });
    std::array::from_fn(|ch| {
        let [a, b, c, d] = taps.map(|s| s[ch]);
        b + 0.5 * f * (c - a + f * (2. * a - 5. * b + 4. * c - d + f * (3. * (b - c) + d - a)))
    })
}

/// Zero crossings per side of the band-limiting kernel.
const SINC_ZEROS: usize = 8;
/// Table entries per zero crossing.
const SINC_RES: usize = 256;
/// Passband edge as a fraction of the output Nyquist frequency.
const SINC_ROLLOFF: f64 = 0.9;
/// Steps above this are filtered as if they were this step: aliasing from more than three
/// octaves of upward transposition is accepted to bound the per-sample cost.
const MAX_FILTERED_STEP: f64 = 8.;
/// Steps from 1 up to `1 + SINC_BLEND` crossfade from Catmull-Rom into the band-limited kernel,
/// so vibrato and bends around the native pitch stay continuous and unity playback is unchanged.
const SINC_BLEND: f64 = 0.25;

fn sinc_table() -> &'static [f32; SINC_ZEROS * SINC_RES + 2] {
    static TABLE: std::sync::OnceLock<[f32; SINC_ZEROS * SINC_RES + 2]> =
        std::sync::OnceLock::new();
    TABLE.get_or_init(|| {
        fn bessel(x: f64) -> f64 {
            let (mut sum, mut term) = (1., 1.);
            for k in 1..40 {
                term *= (x / (2. * f64::from(k))).powi(2);
                sum += term;
            }
            sum
        }
        let beta = 8.;
        std::array::from_fn(|i| {
            let u = i as f64 / SINC_RES as f64;
            if u >= SINC_ZEROS as f64 {
                return 0.;
            }
            let x = std::f64::consts::PI * u;
            let sinc = if i == 0 { 1. } else { x.sin() / x };
            let r = u / SINC_ZEROS as f64;
            (sinc * bessel(beta * (1. - r * r).sqrt()) / bessel(beta)) as f32
        })
    })
}

/// Windowed-sinc read at `pos` with its cutoff lowered to the output Nyquist for `step` source
/// frames per output frame. Weights are normalised so DC passes at unity.
fn sinc_read(
    pos: f64,
    step: f64,
    len: usize,
    wrap: Option<LoopWrap>,
    frame: impl Fn(usize) -> [f32; 2],
) -> [f32; 2] {
    let table = sinc_table();
    let cutoff = SINC_ROLLOFF / step.min(MAX_FILTERED_STEP);
    let support = SINC_ZEROS as f64 / cutoff;
    let first = (pos - support).ceil() as isize;
    let last = (pos + support).floor() as isize;
    let (mut acc, mut total) = ([0f32; 2], 0f32);
    for n in first..=last {
        let u = ((n as f64 - pos).abs() * cutoff * SINC_RES as f64) as f32;
        let i = u as usize;
        if i >= SINC_ZEROS * SINC_RES {
            continue;
        }
        let w = table[i] + (u - i as f32) * (table[i + 1] - table[i]);
        let wrapped = wrap.map_or(n, |loops| loops.tap(n));
        let x = frame(wrapped.clamp(0, len as isize - 1) as usize);
        acc[0] += w * x[0];
        acc[1] += w * x[1];
        total += w;
    }
    if total.abs() < 1e-12 {
        return [0.; 2];
    }
    acc.map(|v| v / total)
}

/// Sample read for transposed playback. At or below unity step this is exactly `interpolate`
/// (with the caller's four-tap loop policy `loops`); above it, content that would fold back
/// past the output Nyquist is removed by a windowed-sinc kernel scaled to the step.
pub(crate) fn resample(
    pos: f64,
    step: f64,
    len: usize,
    loops: Option<(f64, f64)>,
    wrap: Option<LoopWrap>,
    frame: impl Fn(usize) -> [f32; 2] + Copy,
) -> [f32; 2] {
    let narrow = interpolate(pos, len, loops, frame);
    let blend = ((step - 1.) / SINC_BLEND).clamp(0., 1.) as f32;
    if blend.is_nan() || blend <= 0. || len == 0 {
        return narrow;
    }
    let wide = sinc_read(pos, step, len, wrap, frame);
    std::array::from_fn(|ch| narrow[ch] + blend * (wide[ch] - narrow[ch]))
}
