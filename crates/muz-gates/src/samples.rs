//! Sample lengths read from file headers, for static sampler checks.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Length in seconds of a WAV or FLAC file, read from its header without
/// decoding. `None` when the file is missing, unreadable or of another format.
pub fn sample_seconds(path: &Path) -> Option<f64> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    match extension.as_str() {
        "wav" => {
            let reader = hound::WavReader::open(path).ok()?;
            let rate = reader.spec().sample_rate;
            (rate > 0).then(|| f64::from(reader.duration()) / f64::from(rate))
        }
        "flac" => flac_seconds(path),
        _ => None,
    }
}

/// Reads the sample rate and total sample count from a FLAC `STREAMINFO` block.
fn flac_seconds(path: &Path) -> Option<f64> {
    let mut header = [0_u8; 26];
    File::open(path).ok()?.read_exact(&mut header).ok()?;
    // Marker, then a metadata block header whose low seven bits give the type.
    if &header[..4] != b"fLaC" || header[4] & 0x7f != 0 {
        return None;
    }
    let info = &header[18..26];
    let rate = (u32::from(info[0]) << 12) | (u32::from(info[1]) << 4) | (u32::from(info[2]) >> 4);
    let total = (u64::from(info[3] & 0x0f) << 32)
        | u64::from(u32::from_be_bytes([info[4], info[5], info[6], info[7]]));
    // A zero count means the encoder did not record the length.
    (rate > 0 && total > 0).then(|| total as f64 / f64::from(rate))
}

/// Where the engine looks for a zone sample: an absolute path, then the
/// project directory, then the installed sample packs.
fn resolve(root_dir: &Path, raw: &str) -> PathBuf {
    let path = Path::new(raw);
    if path.is_absolute() {
        return path.to_path_buf();
    }
    let local = root_dir.join(path);
    if local.is_file() {
        return local;
    }
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
        .unwrap_or_default();
    data_home.join("mz/packs").join(path)
}

/// Sample lengths by zone path, each file header read once.
pub(crate) struct SampleLengths<'a> {
    root_dir: &'a Path,
    seconds: BTreeMap<String, Option<f64>>,
}

impl<'a> SampleLengths<'a> {
    pub(crate) fn new(root_dir: &'a Path) -> Self {
        Self {
            root_dir,
            seconds: BTreeMap::new(),
        }
    }

    pub(crate) fn seconds(&mut self, zone_path: &str) -> Option<f64> {
        if let Some(known) = self.seconds.get(zone_path) {
            return *known;
        }
        let seconds = sample_seconds(&resolve(self.root_dir, zone_path));
        self.seconds.insert(zone_path.to_owned(), seconds);
        seconds
    }
}
