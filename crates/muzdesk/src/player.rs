//! Level-matched A/B/X bounce player supporting `.wav` (`hound`), `.wv` (`muz_kernels`),
//! and in-process `GraphExecutor` bounces with BS.1770 integrated LUFS matching and
//! 256-sample click-free crossfading on a shared playback timestamp.

use anyhow::{Context, Result};
use muz_gates::AudioMeasurements;
use muz_kernels::read_wavpack_stereo;
use std::path::Path;
use std::sync::Arc;

const CROSSFADE_FRAMES: usize = 256;

/// One stereo bounce clip ready for level-matched A/B/X playback.
#[derive(Clone, Debug)]
pub struct BounceClip {
    pub label: String,
    pub frames: Arc<[[f32; 2]]>,
    pub sample_rate: u32,
    pub integrated_lufs: Option<f64>,
    /// Linear gain multiplier applied to match all loaded clips to the quietest LUFS.
    pub match_gain: f32,
}

impl BounceClip {
    /// Construct a clip from planar stereo `f32` slices, measuring BS.1770 integrated LUFS.
    pub fn from_planar(
        label: impl Into<String>,
        left: &[f32],
        right: &[f32],
        sample_rate: u32,
    ) -> Self {
        let len = left.len().min(right.len());
        let mut frames = Vec::with_capacity(len);
        for i in 0..len {
            frames.push([left[i], right[i]]);
        }
        let meas = AudioMeasurements::new(&left[..len], &right[..len], sample_rate);
        let lufs = if meas.integrated_lufs.is_finite() {
            Some(meas.integrated_lufs)
        } else {
            None
        };
        Self {
            label: label.into(),
            frames: Arc::from(frames),
            sample_rate: sample_rate.max(1),
            integrated_lufs: lufs,
            match_gain: 1.0,
        }
    }

    /// Load a `.wav` or `.wv` bounce file from disk.
    pub fn load_file(label: impl Into<String>, path: &Path) -> Result<Self> {
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if ext == "wv" {
            let (sr, left, right) = read_wavpack_stereo(path)
                .with_context(|| format!("decoding WavPack bounce {}", path.display()))?;
            return Ok(Self::from_planar(label, &left, &right, sr));
        }

        let mut reader = hound::WavReader::open(path)
            .with_context(|| format!("opening WAV bounce {}", path.display()))?;
        let spec = reader.spec();
        anyhow::ensure!(
            (1..=2).contains(&spec.channels) && spec.sample_rate > 0,
            "expected mono or stereo audio with a valid sample rate"
        );
        let ch = spec.channels as usize;
        let samples: Vec<f32> = match spec.sample_format {
            hound::SampleFormat::Float => reader.samples::<f32>().collect::<Result<_, _>>()?,
            hound::SampleFormat::Int => {
                let scale = match spec.bits_per_sample {
                    8 => 128.0_f32,
                    16 => 32768.0_f32,
                    24 => 8_388_608.0_f32,
                    _ => 2_147_483_648.0_f32,
                };
                reader
                    .samples::<i32>()
                    .map(|s| s.map(|v| v as f32 / scale))
                    .collect::<Result<_, _>>()?
            }
        };
        let frame_count = samples.len() / ch;
        let mut left = Vec::with_capacity(frame_count);
        let mut right = Vec::with_capacity(frame_count);
        for f in 0..frame_count {
            let l = samples[f * ch];
            let r = if ch >= 2 { samples[f * ch + 1] } else { l };
            left.push(l);
            right.push(r);
        }
        Ok(Self::from_planar(label, &left, &right, spec.sample_rate))
    }

    /// Duration in seconds.
    pub fn duration_secs(&self) -> f64 {
        if self.sample_rate == 0 || self.frames.len() < 2 {
            0.0
        } else {
            self.frames.len() as f64 / self.sample_rate as f64
        }
    }

    /// Sample clip at `t` seconds with linear interpolation and loudness-matching gain.
    #[inline]
    pub fn sample_at(&self, t: f64) -> [f32; 2] {
        let n = self.frames.len();
        if n == 0 {
            return [0.0, 0.0];
        }
        let pos = (t * self.sample_rate as f64).max(0.0);
        let i = (pos as usize).min(n - 1);
        let next = (i + 1).min(n - 1);
        let frac = (pos - i as f64).clamp(0.0, 1.0) as f32;
        let a = self.frames[i];
        let b = self.frames[next];
        [
            (a[0] + (b[0] - a[0]) * frac) * self.match_gain,
            (a[1] + (b[1] - a[1]) * frac) * self.match_gain,
        ]
    }
}

/// Validated on the decoding thread. Both files must start at the same musical
/// instant. Bounce files have no timecode, so Desk can verify only their lengths.
#[derive(Clone, Debug)]
pub struct MatchedPair([BounceClip; 2]);

impl MatchedPair {
    pub fn new(mut clips: [BounceClip; 2]) -> Result<Self, String> {
        let mut quietest = f64::INFINITY;
        for c in &clips {
            if c.duration_secs() <= 0.0 || !c.frames.iter().flatten().all(|x| x.is_finite()) {
                return Err(format!("{} has empty or invalid audio", c.label));
            }
            let Some(lufs) = c.integrated_lufs.filter(|v| v.is_finite()) else {
                return Err(format!("Cannot measure loudness for {}", c.label));
            };
            quietest = quietest.min(lufs);
        }
        let [a, b] = &clips;
        if (a.duration_secs() - b.duration_secs()).abs()
            > 1.0 / a.sample_rate.min(b.sample_rate) as f64
        {
            return Err(format!(
                "Cannot align {:.4} s with {:.4} s. Use the same span for both bounces.",
                a.duration_secs(),
                b.duration_secs()
            ));
        }
        for clip in &mut clips {
            clip.match_gain =
                10.0_f64.powf((quietest - clip.integrated_lufs.unwrap()) / 20.0) as f32;
            if clip.match_gain == 0.0 {
                return Err("Loudness difference is too large to match".into());
            }
        }
        Ok(Self(clips))
    }

    pub fn clips(&self) -> &[BounceClip; 2] {
        &self.0
    }
}

/// Shared-position A/B/X bounce player with 256-sample crossfade switching.
#[derive(Clone, Debug, Default)]
pub struct BouncePlayer {
    clips: Vec<BounceClip>,
    active: usize,
    shown: Option<usize>,
    fade: Option<(usize, usize)>,
    pub pos_secs: f64,
    pub offset_secs: f64,
    pub enabled: bool,
}

impl BouncePlayer {
    pub fn load(&mut self, clips: MatchedPair, offset_secs: f64, enabled: bool) {
        self.clips = clips.0.into();
        self.active = 0;
        self.shown = None;
        self.fade = None;
        self.pos_secs = 0.0;
        self.offset_secs = offset_secs;
        self.enabled = enabled && !self.clips.is_empty();
    }

    pub fn clear(&mut self) {
        self.clips.clear();
        self.shown = None;
        self.fade = None;
        self.enabled = false;
    }

    pub fn has_clips(&self) -> bool {
        !self.clips.is_empty()
    }

    pub fn clip_count(&self) -> usize {
        self.clips.len()
    }

    pub fn active_index(&self) -> usize {
        self.active
    }

    pub fn clip_lufs(&self, idx: usize) -> Option<f64> {
        self.clips.get(idx).and_then(|c| c.integrated_lufs)
    }

    pub fn span_secs(&self) -> f64 {
        if self.clips.is_empty() {
            0.0
        } else {
            self.clips
                .iter()
                .map(BounceClip::duration_secs)
                .fold(f64::INFINITY, f64::min)
        }
    }

    pub fn switch(&mut self, index: usize) {
        if self.clips.is_empty() {
            return;
        }
        let target = index.min(self.clips.len() - 1);
        if self.active != target {
            self.active = target;
        }
    }

    pub fn seek_secs(&mut self, piece_secs: f64) {
        let len = self.span_secs();
        if len > 0.0 {
            self.pos_secs = (piece_secs - self.offset_secs).clamp(0.0, len);
        } else {
            self.pos_secs = 0.0;
        }
    }

    /// Ignore mixed frames when crediting playback to a candidate.
    pub fn mixed_prefix(&self) -> usize {
        if self.shown.is_some_and(|prev| prev != self.active) {
            CROSSFADE_FRAMES
        } else {
            self.fade.map_or(0, |(_, step)| CROSSFADE_FRAMES - step)
        }
    }

    pub fn ended(&self) -> bool {
        self.pos_secs >= self.span_secs()
    }

    /// Render `frames` into `out_l`/`out_r` at `out_rate`, returning `(peak_l, peak_r)`.
    pub fn render_block(
        &mut self,
        out_rate: u32,
        out_l: &mut [f32],
        out_r: &mut [f32],
        looping: bool,
    ) -> (f32, f32) {
        let n = out_l.len().min(out_r.len());
        out_l[..n].fill(0.0);
        out_r[..n].fill(0.0);
        let len = self.span_secs();
        if self.clips.is_empty() || len <= 0.0 || out_rate == 0 {
            return (0.0, 0.0);
        }

        let active = self.active.min(self.clips.len() - 1);
        if self.shown != Some(active) {
            if let Some(prev) = self.shown {
                self.fade = Some((prev, 0));
            }
            self.shown = Some(active);
        }

        let dt = 1.0 / out_rate as f64;
        let mut t = self.pos_secs.clamp(0.0, len);
        let mut peak_l = 0.0_f32;
        let mut peak_r = 0.0_f32;

        for i in 0..n {
            if t >= len {
                if looping {
                    t -= len;
                    if t >= len {
                        t = 0.0;
                    }
                } else {
                    break;
                }
            }
            let mut s = self.clips[active].sample_at(t);
            if let Some((from, step)) = self.fade {
                let w = step as f32 / CROSSFADE_FRAMES as f32;
                let old = self.clips[from.min(self.clips.len() - 1)].sample_at(t);
                s = [old[0] * (1.0 - w) + s[0] * w, old[1] * (1.0 - w) + s[1] * w];
                self.fade = if step + 1 >= CROSSFADE_FRAMES {
                    None
                } else {
                    Some((from, step + 1))
                };
            }
            out_l[i] = s[0];
            out_r[i] = s[1];
            peak_l = peak_l.max(s[0].abs());
            peak_r = peak_r.max(s[1].abs());
            t += dt;
        }
        self.pos_secs = t;
        (peak_l, peak_r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine_clip(label: &str, hz: f32, amp: f32, sr: u32, secs: f32) -> BounceClip {
        let n = (sr as f32 * secs) as usize;
        let mut l = Vec::with_capacity(n);
        let mut r = Vec::with_capacity(n);
        for i in 0..n {
            let v = amp * (std::f32::consts::TAU * hz * i as f32 / sr as f32).sin();
            l.push(v);
            r.push(v);
        }
        BounceClip::from_planar(label, &l, &r, sr)
    }

    #[test]
    fn lufs_matching_and_crossfade_switch_work() {
        let a = sine_clip("A", 440.0, 0.25, 48_000, 0.6);
        let b = sine_clip("B", 880.0, 0.50, 48_000, 0.6);
        let mut player = BouncePlayer::default();
        player.load(MatchedPair::new([a, b]).unwrap(), 0.0, true);
        assert_eq!(player.clip_count(), 2);
        // Clip B was +6dB louder, so its match_gain should attenuate it toward Clip A.
        assert!(player.clips[1].match_gain < player.clips[0].match_gain);

        let mut ol = [0.0_f32; 256];
        let mut or = [0.0_f32; 256];
        let (pl, pr) = player.render_block(48_000, &mut ol, &mut or, true);
        assert!(pl > 0.05 && pr > 0.05);

        player.switch(1);
        let (pl2, pr2) = player.render_block(48_000, &mut ol, &mut or, true);
        assert!(pl2 > 0.05 && pr2 > 0.05);
        assert_eq!(player.active_index(), 1);
    }

    #[test]
    fn pair_shares_time_origin_and_rejects_unaligned_audio() {
        let a = sine_clip("A", 440.0, 0.3, 44_100, 1.0);
        let b = sine_clip("B", 440.0, 0.1, 48_000, 1.0);
        let mut invalid = b.clone();
        invalid.integrated_lufs = None;
        assert!(MatchedPair::new([a.clone(), invalid]).is_err());
        assert!(MatchedPair::new([a.clone(), sine_clip("C", 440.0, 0.1, 48_000, 0.9)]).is_err());
        let mut player = BouncePlayer::default();
        player.load(MatchedPair::new([a, b]).unwrap(), 3.75, true);
        player.seek_secs(0.0);
        assert_eq!(player.pos_secs, 0.0);
        player.render_block(48_000, &mut [0.0; 480], &mut [0.0; 480], false);
        player.switch(1);
        assert!((player.pos_secs - 0.01).abs() < 1e-8);
        assert_eq!(player.mixed_prefix(), CROSSFADE_FRAMES);
        player.render_block(44_100, &mut [0.0; 441], &mut [0.0; 441], false);
        assert!((player.pos_secs - 0.02).abs() < 1e-8);
        assert_eq!(player.mixed_prefix(), 0);
        player.seek_secs(5.0);
        assert!(player.ended());
    }
}
