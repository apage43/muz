use crate::engine::FrozenStem;
use anyhow::{Result, ensure};
use muz_score::CompiledWorkspace;
use muz_types::SessionTopology;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

const FORMAT: u32 = 1;

#[derive(Debug, Serialize, Deserialize)]
struct Manifest {
    format: u32,
    key: String,
    sample_rate: u32,
    start_frame: u64,
    frames: usize,
    pcm_sha256: String,
}

#[derive(Clone, Debug)]
pub struct CachedAudio {
    pub path: Option<PathBuf>,
    pub start_frame: u64,
    pub pcm: FrozenStem,
}

pub(crate) fn workspace_key(ws: &CompiledWorkspace) -> String {
    let mut hash = Sha256::new();
    for path in &ws.source.loaded_files {
        add(&mut hash, path.as_os_str().as_encoded_bytes());
        if let Some(source) = ws.source.files.get(path) {
            add(&mut hash, source.as_bytes());
        }
    }
    format!("{:x}", hash.finalize())
}

pub(crate) fn asset_key(ws: &CompiledWorkspace, topology: &SessionTopology) -> [u8; 32] {
    let mut hash = Sha256::new();
    for device in &topology.devices {
        let resolved = muz_score::resolve_device_paths(device, &ws.source.root_dir);
        let digest = muz_render::asset_source_digest(&resolved);
        hash.update(device.node_id.0.to_le_bytes());
        hash.update(digest.to_le_bytes());
    }
    hash.finalize().into()
}

pub(crate) fn key(parts: &[&[u8]]) -> String {
    let mut hash = Sha256::new();
    add(&mut hash, muz_graph::identity::AUDIO_BUILD_ID.as_bytes());
    add(&mut hash, &FORMAT.to_le_bytes());
    for part in parts {
        add(&mut hash, part);
    }
    format!("{:x}", hash.finalize())
}

fn add(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

pub(crate) fn freeze_manifest(root: &Path, target: &Path, strip: &str) -> PathBuf {
    let mut hash = Sha256::new();
    add(&mut hash, target.as_os_str().as_encoded_bytes());
    add(&mut hash, strip.as_bytes());
    let id = format!("{:x}", hash.finalize());
    root.join(".muz-freeze").join(format!("{id}.toml"))
}

fn pcm_path(manifest_path: &Path, manifest: &Manifest) -> PathBuf {
    manifest_path.with_file_name(format!("{}-{}.wav", manifest.key, manifest.pcm_sha256))
}

fn valid_digest(digest: &str) -> bool {
    digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(crate) fn load(
    path: &Path,
    key: &str,
    rate: u32,
    start_frame: u64,
    cancel: &AtomicBool,
) -> Result<CachedAudio> {
    let manifest: Manifest = toml::from_str(&fs::read_to_string(path)?)?;
    ensure!(manifest.format == FORMAT && manifest.key == key && manifest.sample_rate == rate);
    ensure!(manifest.start_frame == start_frame && manifest.frames > 0);
    let pcm_path = pcm_path(path, &manifest);
    load_pcm(
        &pcm_path,
        rate,
        start_frame,
        manifest.frames,
        &manifest.pcm_sha256,
        cancel,
    )
}

pub(crate) fn load_artifact(
    path: &Path,
    rate: u32,
    start_frame: u64,
    frames: usize,
    cancel: &AtomicBool,
) -> Result<CachedAudio> {
    let stem = path
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let (key, digest) = stem.split_once('-').unwrap_or_default();
    ensure!(valid_digest(key));
    load_pcm(path, rate, start_frame, frames, digest, cancel)
}

fn load_pcm(
    pcm_path: &Path,
    rate: u32,
    start_frame: u64,
    frames: usize,
    expected_digest: &str,
    cancel: &AtomicBool,
) -> Result<CachedAudio> {
    ensure!(valid_digest(expected_digest) && frames > 0);
    let mut wav = hound::WavReader::open(pcm_path)?;
    let spec = wav.spec();
    ensure!(
        spec.sample_rate == rate
            && spec.channels == 2
            && spec.bits_per_sample == 32
            && spec.sample_format == hound::SampleFormat::Float
            && wav.duration() as usize == frames
            && fs::metadata(pcm_path)?.len() == 68 + 8 * frames as u64
    );
    let mut pcm = (Vec::with_capacity(frames), Vec::with_capacity(frames));
    let mut digest = Sha256::new();
    let mut samples = wav.samples::<f32>();
    while let Some(left) = samples.next() {
        if pcm.0.len() % 8192 == 0 {
            ensure!(!cancel.load(Ordering::Relaxed));
        }
        let left = left?;
        let right = samples
            .next()
            .ok_or(hound::Error::FormatError("missing sample"))??;
        ensure!(left.is_finite() && right.is_finite());
        digest.update(left.to_le_bytes());
        digest.update(right.to_le_bytes());
        pcm.0.push(left);
        pcm.1.push(right);
    }
    ensure!(format!("{:x}", digest.finalize()) == expected_digest);
    Ok(CachedAudio {
        path: Some(pcm_path.to_path_buf()),
        start_frame,
        pcm: Arc::new(pcm),
    })
}

pub(crate) fn publish(
    path: Option<&Path>,
    key: &str,
    rate: u32,
    start_frame: u64,
    pcm: (Vec<f32>, Vec<f32>),
    cancel: &AtomicBool,
) -> Result<CachedAudio> {
    ensure!(!cancel.load(Ordering::Relaxed));
    ensure!(!pcm.0.is_empty() && pcm.0.len() == pcm.1.len());
    let pcm = Arc::new(pcm);
    let Some(path) = path else {
        return Ok(CachedAudio {
            path: None,
            start_frame,
            pcm,
        });
    };
    let dir = path.parent().expect("cache manifest directory");
    fs::create_dir_all(dir)?;
    let temp_pcm = TempFile::new(dir)?;
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: rate,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut digest = Sha256::new();
    let mut wav = hound::WavWriter::new(std::io::BufWriter::new(File::create(&temp_pcm.0)?), spec)?;
    for (index, (&left, &right)) in pcm.0.iter().zip(&pcm.1).enumerate() {
        if index % 8192 == 0 {
            ensure!(!cancel.load(Ordering::Relaxed));
        }
        ensure!(left.is_finite() && right.is_finite());
        digest.update(left.to_le_bytes());
        digest.update(right.to_le_bytes());
        wav.write_sample(left)?;
        wav.write_sample(right)?;
    }
    wav.finalize()?;
    File::open(&temp_pcm.0)?.sync_all()?;
    let manifest = Manifest {
        format: FORMAT,
        key: key.to_owned(),
        sample_rate: rate,
        start_frame,
        frames: pcm.0.len(),
        pcm_sha256: format!("{:x}", digest.finalize()),
    };
    let final_pcm = pcm_path(path, &manifest);
    fs::rename(&temp_pcm.0, &final_pcm)?;
    let temp_manifest = TempFile::new(dir)?;
    let mut file = File::create(&temp_manifest.0)?;
    file.write_all(toml::to_string(&manifest)?.as_bytes())?;
    file.sync_all()?;
    ensure!(!cancel.load(Ordering::Relaxed));
    fs::rename(&temp_manifest.0, path)?;
    Ok(CachedAudio {
        path: Some(final_pcm),
        start_frame,
        pcm,
    })
}

struct TempFile(PathBuf);

impl TempFile {
    fn new(dir: &Path) -> std::io::Result<Self> {
        let path = dir.join(format!(".{}.tmp", muz_workspace::generate_ulid()));
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        Ok(Self(path))
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

// The active strip points at an immutable artifact only after its job passed
// the desk's source, target and job fences.
pub(crate) fn activate_freeze(path: &Path, artifact: &Path) -> std::io::Result<()> {
    let temp = TempFile::new(path.parent().expect("freeze directory"))?;
    fs::copy(artifact, &temp.0)?;
    File::open(&temp.0)?.sync_all()?;
    fs::rename(&temp.0, path)
}
