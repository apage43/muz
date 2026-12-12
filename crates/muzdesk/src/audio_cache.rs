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
    #[serde(default)]
    receipt: Option<muz_proto::RecordingReceipt>,
}

#[derive(Clone, Debug)]
pub struct CachedAudio {
    pub receipt: Option<Box<muz_proto::RecordingReceipt>>,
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

pub(crate) fn asset_key(ws: &CompiledWorkspace, topology: &SessionTopology, rate: u32) -> [u8; 32] {
    let mut hash = Sha256::new();
    for device in &topology.devices {
        let resolved = muz_score::resolve_device_paths(device, &ws.source.root_dir);
        let digest = if resolved.is_external_plugin() {
            muz_plugins::plugin_input_fingerprint(&resolved, rate, true)
        } else {
            muz_render::asset_source_digest(&resolved)
        };
        hash.update(device.node_id.0.to_le_bytes());
        hash.update(digest.to_le_bytes());
    }
    if topology
        .devices
        .iter()
        .any(|dev| dev.spec.category == muz_types::DeviceCategory::VocalSynth)
        && vocal_inputs(ws, topology, &mut hash).is_none()
    {
        // Unresolved inputs cannot identify reusable audio. Allow the
        // renderer to report the cause or supply its configured fallback.
        add(&mut hash, muz_workspace::generate_ulid().as_bytes());
    }
    hash.finalize().into()
}

fn vocal_inputs(ws: &CompiledWorkspace, topo: &SessionTopology, hash: &mut Sha256) -> Option<()> {
    use muz_plugins::{VocalBackend, VocalCache, plan_vocal_phrases_for};
    let plan = muz_perform::PerformancePlan::new(ws, topo);
    let root = Some(ws.source.root_dir.as_path());
    let backend = VocalBackend::try_resolve_for_piece(root).ok()?.backend;
    let cache = std::sync::OnceLock::new();
    for tr in &topo.tracks {
        let Some(dev) = topo.devices.iter().find(|d| {
            Some(d.node_id) == tr.instrument_node
                && d.spec.category == muz_types::DeviceCategory::VocalSynth
        }) else {
            continue;
        };
        let performance = plan.track(&tr.track_id)?;
        let performed = performance.performed().ok()?;
        let (requests, _) = muz_workspace::build_vocal_synth_requests_canonical(
            ws,
            &performance.written().score.part_id,
            Some(dev),
            &performed.tones,
            topo,
        )
        .ok()?;
        for req in requests {
            let identity = backend.identity(&req.voice_id, root).ok()?;
            add(hash, identity.digest.as_bytes());
            if matches!(backend, VocalBackend::Command { .. }) {
                let cache = cache
                    .get_or_init(|| VocalCache::open_default_configured().ok())
                    .as_ref()?;
                for phrase in plan_vocal_phrases_for(&req, &identity).ok()? {
                    add(hash, phrase.request.request_digest.as_bytes());
                    // A missing phrase may be synthesized during the bounce.
                    // Do not publish preview or generated audio as a stable hit.
                    add(hash, &cache.phrase_audio_digest(&phrase)?);
                }
            }
        }
    }
    Some(())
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
    if let Some(r) = &manifest.receipt {
        ensure!(
            r.version == 1
                && r.sample_rate == rate
                && r.start_frame == start_frame
                && r.identity.audio_build == muz_graph::identity::AUDIO_BUILD_ID
                && r.pcm_sha256 == manifest.pcm_sha256
        );
    }
    let mut audio = load_pcm(
        &pcm_path,
        rate,
        start_frame,
        manifest.frames,
        &manifest.pcm_sha256,
        cancel,
    )?;
    audio.receipt = manifest.receipt.map(Box::new);
    Ok(audio)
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
    if let Ok(file) = File::options().write(true).open(pcm_path) {
        let _ = file.set_modified(std::time::SystemTime::now());
    }
    Ok(CachedAudio {
        receipt: None,
        path: Some(pcm_path.to_path_buf()),
        start_frame,
        pcm: Arc::new(pcm),
    })
}

// Separate per-directory limits for disposable bounces and project freezes.
// Active freeze manifests pin their PCM. Only recognizable cache files are
// candidates for eviction, never a reviewed recording or an unrelated WAV.
const AUDIO_BUDGET: u64 = 2 << 30;

fn reserve(dir: &Path, required: u64, budget: u64, protect: &Path) -> Result<()> {
    use std::collections::BTreeSet;
    ensure!(required <= budget);
    let mut pinned = BTreeSet::new();
    let mut entries = Vec::new();
    let mut total = required;
    let freeze = dir.file_name().is_some_and(|name| name == ".muz-freeze");
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let path = entry.path();
        let Some(name) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        match path.extension().and_then(|s| s.to_str()) {
            Some("wav")
                if name
                    .split_once('-')
                    .is_some_and(|(a, b)| valid_digest(a) && valid_digest(b)) => {}
            Some("toml") if freeze && valid_digest(name) => {
                if let Ok(manifest) = toml::from_str::<Manifest>(&fs::read_to_string(&path)?)
                    && valid_digest(&manifest.key)
                    && valid_digest(&manifest.pcm_sha256)
                {
                    pinned.insert(pcm_path(&path, &manifest));
                }
                continue;
            }
            Some("toml") if valid_digest(name.strip_prefix("freeze-").unwrap_or(name)) => {}
            _ => continue,
        }
        if path != protect {
            let meta = entry.metadata()?;
            total = total.saturating_add(meta.len());
            entries.push((meta.modified()?, path, meta.len()));
        }
    }
    entries.sort_unstable();
    for (_, path, len) in entries {
        if total <= budget {
            break;
        }
        if !pinned.contains(&path) {
            fs::remove_file(path)?;
            total -= len;
        }
    }
    ensure!(total <= budget, "active freezes occupy the cache budget");
    Ok(())
}

pub(crate) fn publish(
    path: Option<&Path>,
    key: &str,
    rate: u32,
    start_frame: u64,
    pcm: (Vec<f32>, Vec<f32>),
    receipt: Option<Box<muz_proto::RecordingReceipt>>,
    cancel: &AtomicBool,
) -> Result<CachedAudio> {
    ensure!(!cancel.load(Ordering::Relaxed));
    ensure!(!pcm.0.is_empty() && pcm.0.len() == pcm.1.len());
    let pcm = Arc::new(pcm);
    ensure!(pcm.0.iter().chain(&pcm.1).all(|s| s.is_finite()));
    let saved = path.and_then(|path| {
        write_cache(
            path,
            key,
            rate,
            start_frame,
            &pcm,
            receipt.as_deref(),
            cancel,
        )
        .ok()
    });
    ensure!(!cancel.load(Ordering::Relaxed));
    Ok(CachedAudio {
        receipt,
        path: saved,
        start_frame,
        pcm,
    })
}

fn write_cache(
    path: &Path,
    key: &str,
    rate: u32,
    start_frame: u64,
    pcm: &FrozenStem,
    receipt: Option<&muz_proto::RecordingReceipt>,
    cancel: &AtomicBool,
) -> Result<PathBuf> {
    ensure!(valid_digest(key) && (pcm.0.len() as u64) * 8 + 68 <= AUDIO_BUDGET);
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
        receipt: receipt.cloned(),
    };
    let final_pcm = pcm_path(path, &manifest);
    let temp_manifest = TempFile::new(dir)?;
    let mut file = File::create(&temp_manifest.0)?;
    file.write_all(toml::to_string(&manifest)?.as_bytes())?;
    file.sync_all()?;
    ensure!(!cancel.load(Ordering::Relaxed));
    let lock = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(dir.join(".publish.lock"))?;
    lock.lock()?;
    let required = fs::metadata(&temp_pcm.0)?.len() + file.metadata()?.len();
    reserve(dir, required, AUDIO_BUDGET, &final_pcm)?;
    fs::rename(&temp_pcm.0, &final_pcm)?;
    fs::rename(&temp_manifest.0, path)?;
    Ok(final_pcm)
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
    let dir = path.parent().expect("freeze directory");
    let lock = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(dir.join(".publish.lock"))?;
    lock.try_lock()?;
    let temp = TempFile::new(dir)?;
    fs::copy(artifact, &temp.0)?;
    File::open(&temp.0)?.sync_all()?;
    fs::rename(&temp.0, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserve_evicts_only_disposable_files_and_pins_active_freezes() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join(".muz-freeze");
        let key = key(&[b"one"]);
        let artifact = dir.join(format!("freeze-{key}.toml"));
        let active = dir.join(format!("{}.toml", "a".repeat(64)));
        let audio = publish(
            Some(&artifact),
            &key,
            48000,
            0,
            (vec![0.1; 100], vec![0.2; 100]),
            None,
            &AtomicBool::new(false),
        )
        .unwrap();
        let pcm = audio.path.unwrap();
        activate_freeze(&active, &artifact).unwrap();
        let unrelated = dir.join("reviewed.wav");
        fs::write(&unrelated, [0; 100]).unwrap();
        let other = dir.join(format!("{}-{}.wav", "c".repeat(64), "b".repeat(64)));
        fs::write(&other, [0; 300]).unwrap();
        let next = dir.join("next");
        assert!(reserve(&dir, 100, 900, &next).is_err());
        assert!(pcm.is_file() && active.is_file() && unrelated.is_file());
        assert!(!other.exists());
        assert!(load(&active, &key, 48000, 0, &AtomicBool::new(false)).is_ok());
        fs::remove_file(active).unwrap();
        reserve(&dir, 100, 900, &next).unwrap();
        assert!(!pcm.exists() && unrelated.is_file());
    }
}
