//! Reference-counted files for the control channel's large stereo payloads.
//! The sender owns the files through its pending commands and recovery state.
//! Receivers get names and checksums only. All I/O is on control threads.
use super::{BounceClip, BouncePlayback, FrozenInput, FrozenInputs, FrozenStem, MatchedPair};
use anyhow::{Context, Result, ensure};
use muz_types::{FormSpine, NodeId};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Weak};
use tempfile::TempPath;

const PREFIX: &str = "mz-engine-pcm-";
const FRAME: usize = 8;
const CHUNK: usize = 4096 * FRAME;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct FileId {
    path: PathBuf,
    frames: usize,
    digest: [u8; 32],
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Audio {
    id: FileId,
    #[serde(skip)]
    owner: Option<Arc<TempPath>>,
}

impl PartialEq for Audio {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

// Frozen sets often change by one input. Share immutable channels between
// overlapping sets on either side, without pinning a file or PCM buffer.
type Channels = (Vec<f32>, Vec<f32>);
type Captured = BTreeSet<NodeId>;
#[derive(Default)]
struct Cache {
    saved: Vec<(Weak<Channels>, FileId, Weak<TempPath>)>,
    loaded: BTreeMap<FileId, (Weak<Channels>, Weak<Captured>)>,
}
thread_local! {
    static CACHE: RefCell<Cache> = RefCell::default();
}

impl Audio {
    fn write(frames: usize, mut frame: impl FnMut(usize) -> [f32; 2]) -> Result<Self> {
        let mut file = tempfile::Builder::new().prefix(PREFIX).tempfile()?;
        let mut bytes = [0u8; CHUNK];
        let mut digest = Sha256::new();
        for start in (0..frames).step_by(CHUNK / FRAME) {
            let part = &mut bytes[..(frames - start).min(CHUNK / FRAME) * FRAME];
            for (i, pair) in part.as_chunks_mut::<FRAME>().0.iter_mut().enumerate() {
                let [l, r] = frame(start + i);
                pair[..4].copy_from_slice(&l.to_le_bytes());
                pair[4..].copy_from_slice(&r.to_le_bytes());
            }
            file.write_all(part)?;
            digest.update(&*part);
        }
        let owner = Arc::new(file.into_temp_path());
        let id = FileId {
            path: owner.to_path_buf(),
            frames,
            digest: digest.finalize().into(),
        };
        Ok(Self {
            id,
            owner: Some(owner),
        })
    }

    fn planar(pcm: &FrozenStem) -> Result<Self> {
        let key = Arc::downgrade(pcm);
        CACHE.with_borrow_mut(|cache| {
            cache
                .saved
                .retain(|(input, _, path)| input.strong_count() != 0 && path.strong_count() != 0);
            for (input, id, path) in &cache.saved {
                if input.ptr_eq(&key)
                    && let Some(owner) = path.upgrade()
                {
                    return Ok(Self {
                        id: id.clone(),
                        owner: Some(owner),
                    });
                }
            }
            let (l, r) = &**pcm;
            ensure!(l.len() == r.len(), "mismatched stereo channels");
            let audio = Self::write(l.len(), |i| [l[i], r[i]])?;
            cache.saved.push((
                key,
                audio.id.clone(),
                Arc::downgrade(audio.owner.as_ref().unwrap()),
            ));
            Ok(audio)
        })
    }

    fn open(&self) -> Result<File> {
        let path = &self.id.path;
        ensure!(
            path.parent().is_some_and(|p| p == std::env::temp_dir())
                && path
                    .file_name()
                    .and_then(|p| p.to_str())
                    .is_some_and(|s| s.starts_with(PREFIX)),
            "invalid engine media path"
        );
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = options.open(path).context("opening engine media")?;
        let metadata = file.metadata()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            ensure!(metadata.mode() & 0o077 == 0, "engine media must be private");
        }
        let size = self
            .id
            .frames
            .checked_mul(FRAME)
            .context("media length overflow")?;
        ensure!(
            metadata.is_file() && metadata.len() == size as u64,
            "wrong engine media size"
        );
        Ok(file)
    }

    fn read(&self, mut file: File, mut frame: impl FnMut(usize, [f32; 2])) -> Result<()> {
        let mut bytes = [0u8; CHUNK];
        let mut digest = Sha256::new();
        for start in (0..self.id.frames).step_by(CHUNK / FRAME) {
            let part = &mut bytes[..(self.id.frames - start).min(CHUNK / FRAME) * FRAME];
            file.read_exact(part)?;
            digest.update(&*part);
            for (i, pair) in part.as_chunks::<FRAME>().0.iter().enumerate() {
                let l = f32::from_le_bytes(pair[..4].try_into().unwrap());
                let r = f32::from_le_bytes(pair[4..].try_into().unwrap());
                frame(start + i, [l, r]);
            }
        }
        ensure!(
            <[u8; 32]>::from(digest.finalize()) == self.id.digest,
            "engine media changed"
        );
        Ok(())
    }

    fn channels(&self) -> Result<FrozenStem> {
        let file = self.open()?;
        let (mut l, mut r) = (Vec::new(), Vec::new());
        l.try_reserve_exact(self.id.frames)?;
        r.try_reserve_exact(self.id.frames)?;
        self.read(file, |_, [a, b]| {
            l.push(a);
            r.push(b);
        })?;
        Ok(Arc::new((l, r)))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct FrozenRef {
    pcm: Audio,
    captured: Captured,
}

impl FrozenRef {
    pub(crate) fn save(input: &FrozenInput) -> Result<Self> {
        Ok(Self {
            pcm: Audio::planar(&input.pcm)?,
            captured: (*input.captured).clone(),
        })
    }

    pub(crate) fn load(&self) -> Result<FrozenInput> {
        CACHE.with_borrow_mut(|cache| {
            cache.loaded.retain(|_, (pcm, _)| pcm.strong_count() != 0);
            if let Some((pcm, nodes)) = cache.loaded.get(&self.pcm.id)
                && let Some(pcm) = pcm.upgrade()
            {
                let captured = nodes
                    .upgrade()
                    .filter(|set| **set == self.captured)
                    .unwrap_or_else(|| Arc::new(self.captured.clone()));
                return Ok(FrozenInput { pcm, captured });
            }
            let pcm = self.pcm.channels()?;
            let captured = Arc::new(self.captured.clone());
            cache.loaded.insert(
                self.pcm.id.clone(),
                (Arc::downgrade(&pcm), Arc::downgrade(&captured)),
            );
            Ok(FrozenInput { pcm, captured })
        })
    }
}

pub(crate) fn save_slots(slots: &FrozenInputs) -> Result<Vec<Option<FrozenRef>>> {
    slots
        .iter()
        .map(|f| f.as_ref().map(FrozenRef::save).transpose())
        .collect()
}
pub(crate) fn load_slots(slots: &[Option<FrozenRef>]) -> Result<FrozenInputs> {
    slots
        .iter()
        .map(|f| f.as_ref().map(FrozenRef::load).transpose())
        .collect()
}
pub(crate) fn save_map(
    inputs: &BTreeMap<NodeId, FrozenInput>,
) -> Result<BTreeMap<NodeId, FrozenRef>> {
    inputs
        .iter()
        .map(|(&node, input)| Ok((node, FrozenRef::save(input)?)))
        .collect()
}
pub(crate) fn load_map(
    inputs: &BTreeMap<NodeId, FrozenRef>,
) -> Result<BTreeMap<NodeId, FrozenInput>> {
    inputs
        .iter()
        .map(|(&node, input)| Ok((node, input.load()?)))
        .collect()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct BounceRef {
    pcm: Audio,
    record_id: u64,
    start: u64,
    rate: u32,
    spine: FormSpine,
}

impl BounceRef {
    pub(crate) fn save(bounce: &BouncePlayback) -> Result<Self> {
        Ok(Self {
            pcm: Audio::planar(&bounce.pcm)?,
            record_id: bounce.record_id,
            start: bounce.start,
            rate: bounce.rate,
            spine: (*bounce.spine).clone(),
        })
    }
    pub(crate) fn load(&self) -> Result<BouncePlayback> {
        ensure!(
            self.rate != 0 && self.start.checked_add(self.pcm.id.frames as u64).is_some(),
            "invalid bounce timing"
        );
        let mut bounce =
            BouncePlayback::new(self.start, self.pcm.channels()?, self.rate, &self.spine);
        bounce.record_id = self.record_id;
        Ok(bounce)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct ClipRef {
    label: String,
    pcm: Audio,
    rate: u32,
    lufs: f64,
}
impl ClipRef {
    fn save(clip: &BounceClip) -> Result<Self> {
        Ok(Self {
            label: clip.label.clone(),
            pcm: Audio::write(clip.frames.len(), |i| clip.frames[i])?,
            rate: clip.sample_rate,
            lufs: clip.integrated_lufs.context("unmeasured clip")?,
        })
    }

    fn load(&self) -> Result<BounceClip> {
        ensure!(self.rate != 0, "invalid clip rate");
        let file = self.pcm.open()?;
        let mut frames: Arc<[[f32; 2]]> =
            Arc::from_iter(std::iter::repeat_n([0.; 2], self.pcm.id.frames));
        let out = Arc::get_mut(&mut frames).unwrap();
        self.pcm.read(file, |i, pair| out[i] = pair)?;
        Ok(BounceClip {
            label: self.label.clone(),
            frames,
            sample_rate: self.rate,
            integrated_lufs: Some(self.lufs),
            match_gain: 1.,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct PairRef([ClipRef; 2]);
impl PairRef {
    pub(crate) fn save(pair: &MatchedPair) -> Result<Self> {
        let [a, b] = pair.clips();
        Ok(Self([ClipRef::save(a)?, ClipRef::save(b)?]))
    }
    pub(crate) fn load(&self) -> Result<MatchedPair> {
        let [a, b] = &self.0;
        MatchedPair::new([a.load()?, b.load()?]).map_err(anyhow::Error::msg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stem() -> FrozenStem {
        Arc::new((vec![-0., f32::from_bits(1), 0.875], vec![0.25, -0.75, -0.]))
    }

    #[test]
    fn media_wire_enters_new_process() -> Result<()> {
        const FIXTURE: &str = "MZ_TEST_ENGINE_MEDIA_REFS";
        const ACK: &str = "verified both channels and clip gains";
        if let Ok(json) = std::env::var(FIXTURE) {
            let (pair, bounce, slots, map): (
                PairRef,
                BounceRef,
                Vec<Option<FrozenRef>>,
                BTreeMap<NodeId, FrozenRef>,
            ) = serde_json::from_str(&json)?;
            let clips = pair.load()?;
            let [a, b] = clips.clips();
            assert_eq!((a.label.as_str(), b.label.as_str()), ("a", "b"));
            assert_eq!(a.frames.len(), CHUNK / FRAME + 1);
            assert_eq!(a.frames.last().unwrap()[0].to_bits(), (-0.0_f32).to_bits());
            assert_eq!(b.frames[0][1].to_bits(), 1);
            assert_eq!(a.sample_rate, 44100);
            assert_eq!(a.match_gain, 1.0);
            assert_eq!(b.match_gain, 10f64.powf(-6.0 / 20.0) as f32);
            let clip = bounce.load()?;
            assert_eq!((clip.record_id, clip.start, clip.rate), (91, 73, 48000));
            assert_eq!(clip.spine.tail_s, Some(0.1234567890123456));
            assert_eq!(*clip.pcm, *stem());
            let inputs = load_slots(&slots)?;
            assert!(inputs[0].is_none());
            let single = inputs[1].as_ref().unwrap();
            assert_eq!(single.pcm.1[2].to_bits(), (-0.0_f32).to_bits());
            assert_eq!(*single.captured, BTreeSet::from([NodeId(7)]));
            let prepared = load_map(&map)?;
            assert!(super::super::same_frozen_input(
                Some(single),
                prepared.get(&NodeId(1))
            ));
            println!("{ACK}");
            return Ok(());
        }

        let clip = |label: &str, lufs| BounceClip {
            label: label.into(),
            frames: Arc::from(vec![[-0., f32::from_bits(1)]; CHUNK / FRAME + 1]),
            sample_rate: 44100,
            integrated_lufs: Some(lufs),
            match_gain: 1.,
        };
        let pair = MatchedPair::new([clip("a", -18.), clip("b", -12.)]).unwrap();
        let input = FrozenInput {
            pcm: stem(),
            captured: Arc::new(BTreeSet::from([NodeId(7)])),
        };
        let spine = FormSpine {
            tail_s: Some(0.1234567890123456),
            ..Default::default()
        };
        let mut bounce = BouncePlayback::new(73, input.pcm.clone(), 48000, &spine);
        bounce.record_id = 91;
        let pending = (
            PairRef::save(&pair)?,
            BounceRef::save(&bounce)?,
            save_slots(&vec![None, Some(input.clone())])?,
            save_map(&BTreeMap::from([(NodeId(1), input)]))?,
        );
        assert_eq!(pending.1.pcm, pending.3[&NodeId(1)].pcm);
        let recovery = pending.clone();
        let json = serde_json::to_string(&pending)?;
        assert!(json.len() < 8192, "stereo samples escaped onto the wire");
        drop(pending);
        let output = std::process::Command::new(std::env::current_exe()?)
            .args(["media::tests::media_wire_enters_new_process", "--nocapture"])
            .env(FIXTURE, json)
            .output()?;
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains(ACK),
            "{output:?}"
        );
        let path = recovery.1.pcm.id.path.clone();
        assert!(path.exists());
        drop(recovery);
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn media_rejects_a_missing_or_changed_file_before_install() -> Result<()> {
        let mut sample = FrozenInput {
            pcm: stem(),
            captured: Arc::default(),
        };
        let pending = FrozenRef::save(&sample)?;
        let received: FrozenRef = serde_json::from_slice(&serde_json::to_vec(&pending)?)?;
        assert_eq!(pending, received);
        let path = &received.pcm.id.path;
        std::fs::write(path, vec![0; 3 * FRAME])?;
        assert!(received.load().unwrap_err().to_string().contains("changed"));
        std::fs::write(path, [])?;
        assert!(received.load().is_err());
        drop(pending);
        assert!(!path.exists());
        assert!(received.load().is_err());
        sample.pcm = Arc::new((vec![1.], vec![]));
        assert!(FrozenRef::save(&sample).is_err());
        Ok(())
    }
}
