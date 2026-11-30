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
    let (mut l, mut r) = (Vec::new(), Vec::new());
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
    let convert = |x: &[u8]| match (kind, width) {
        (3, _) => f32::from_le_bytes(x.try_into().unwrap()),
        (_, 1) => (x[0] as f32 - 128.) / 128.,
        (_, 2) => i16::from_le_bytes(x.try_into().unwrap()) as f32 / 32768.,
        (_, 3) => i32::from_le_bytes([0, x[0], x[1], x[2]]) as f32 / 2147483648.,
        _ => i32::from_le_bytes(x.try_into().unwrap()) as f32 / 2147483648.,
    };
    let stereo = split(
        rate,
        channels.into(),
        data.chunks_exact(width)
            .map(|x| Ok::<_, io::Error>(convert(x))),
    )?;
    Ok(Recording {
        stereo,
        channels,
        meta,
    })
}
pub(crate) fn wav(input: impl Read) -> io::Result<Stereo> {
    Ok(decode_wav(input)?.stereo)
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
        let wrapped = if let Some((a, b)) = loops {
            let x = n as f64;
            if x < a || x >= b {
                (a + (x - a).rem_euclid(b - a)).floor() as isize
            } else {
                n
            }
        } else {
            n
        };
        frame(wrapped.clamp(0, len as isize - 1) as usize)
    });
    std::array::from_fn(|ch| {
        let [a, b, c, d] = taps.map(|s| s[ch]);
        b + 0.5 * f * (c - a + f * (2. * a - 5. * b + 4. * c - d + f * (3. * (b - c) + d - a)))
    })
}
