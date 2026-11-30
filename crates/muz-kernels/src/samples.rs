use std::{
    fs::File,
    io::{self, BufReader, Read},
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
pub(crate) fn wav(input: impl Read) -> io::Result<Stereo> {
    let mut reader = hound::WavReader::new(input).map_err(io::Error::other)?;
    let spec = reader.spec();
    if spec.sample_format == hound::SampleFormat::Float {
        split(
            spec.sample_rate,
            spec.channels.into(),
            reader.samples::<f32>(),
        )
    } else {
        let scale = 2f32.powi(1 - i32::from(spec.bits_per_sample));
        split(
            spec.sample_rate,
            spec.channels.into(),
            reader.samples::<i32>().map(|s| s.map(|v| v as f32 * scale)),
        )
    }
}
pub(crate) fn load(path: &Path) -> io::Result<Stereo> {
    match path
        .extension()
        .and_then(|x| x.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "wav" => wav(BufReader::new(File::open(path)?)),
        "wv" => crate::read_wavpack_stereo(path),
        "flac" => {
            let mut reader = claxon::FlacReader::open(path).map_err(io::Error::other)?;
            let info = reader.streaminfo();
            let scale = 2f32.powi(1 - info.bits_per_sample as i32);
            split(
                info.sample_rate,
                info.channels,
                reader.samples().map(|s| s.map(|v| v as f32 * scale)),
            )
        }
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}
