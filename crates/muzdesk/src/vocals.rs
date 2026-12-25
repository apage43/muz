//! Vocal track & lyric model for `mz desk` (v1 parity):
//! - Breath-delimited lyric phrases (`sung()` hyphen joining, 44-char clipped playhead readout)
//! - Per-note inline syllable labels (excluding melisma continuations)
//! - Multi-voice lead-over-harmony priority for the top-bar live playhead lyric strip
//! - Vocal synthesis backend / cache status inspection and background synthesis requests.

use crate::engine::{DEFAULT_SAMPLE_RATE, build_vocal_synth_requests_for_track};
#[cfg(test)]
use muz_perform::lower_part_performed;
use muz_plugins::vocal_runner::{VocalBackend, VocalCache, plan_vocal_phrases_for_piece};
use muz_score::{ScoreEvent, resolve_pitch};
use muz_types::{DeviceCategory, NodeId, ScoreTick, VocalMode, VoiceMode};
use std::collections::BTreeMap;

/// Maximum characters displayed in the top-bar live lyric readout (matches v1).
pub const LYRIC_CHARS: usize = 44;

/// Default breath gap (seconds) that splits consecutive vocal phrases (matches `vocal_runner`).
const PHRASE_GAP_SECS: f64 = 0.5;
const MAX_PHRASE_SECS: f64 = 22.0;

/// Join hyphenated lyric syllables into natural sung words:
/// `"wa- ter"` / `"be- -hind"` -> `"water"` / `"behind"`.
pub fn sung(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut join_next = false;
    for tok in raw.split_whitespace() {
        let stripped_left = tok.trim_start_matches('-');
        let ends_hyphen = stripped_left.ends_with('-');
        let body = stripped_left.trim_end_matches('-');
        if body.is_empty() {
            if ends_hyphen {
                join_next = true;
            }
            continue;
        }
        if !out.is_empty() && !join_next {
            out.push(' ');
        }
        out.push_str(body);
        join_next = ends_hyphen;
    }
    out
}

/// Truncate a lyric line to `max_chars` Unicode scalar values, appending `…` if clipped.
pub fn clip_lyric(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    while out.ends_with(' ') {
        out.pop();
    }
    out.push('…');
    out
}

/// One inline syllable label anchored to a melodic note in Arrangement / Sketch lanes.
#[derive(Clone, Debug, PartialEq)]
pub struct DeskSyllableLabel {
    pub at_tick: ScoreTick,
    pub end_tick: ScoreTick,
    pub midi: f32,
    pub text: String,
    pub melisma: bool,
}

/// One breath-delimited sung phrase on a vocal track.
#[derive(Clone, Debug, PartialEq)]
pub struct DeskVocalPhrase {
    pub start_tick: ScoreTick,
    pub end_tick: ScoreTick,
    pub start_s: f64,
    pub dur_s: f64,
    pub text: String,
    pub sung_text: String,
    pub cached: bool,
    pub has_expr: bool,
}

/// Vocal metadata, cache status, phrases, and inline syllable labels for one track.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DeskVocalTrack {
    pub track_idx: usize,
    pub track_id: String,
    pub part_id: String,
    pub device_node: Option<NodeId>,
    pub voice: String,
    pub mode: String,
    pub backend_label: String,
    pub has_external_backend: bool,
    pub phrases: Vec<DeskVocalPhrase>,
    pub syllables: Vec<DeskSyllableLabel>,
}

impl DeskVocalTrack {
    pub fn cached_count(&self) -> usize {
        self.phrases.iter().filter(|p| p.cached).count()
    }

    pub fn missing_count(&self) -> usize {
        if !self.has_external_backend {
            return 0;
        }
        self.phrases.iter().filter(|p| !p.cached).count()
    }

    pub fn status_summary(&self) -> String {
        let total = self.phrases.len();
        if total == 0 {
            return "no phrases".to_owned();
        }
        if !self.has_external_backend {
            return self.backend_label.clone();
        }
        let missing = self.missing_count();
        if missing == 0 {
            format!("{total} cached")
        } else if missing == total {
            format!("Built-in preview · {missing} uncached")
        } else {
            format!("{} cached · {missing} preview", total - missing)
        }
    }
}

/// A job-local snapshot. The external worker counts phrase occurrences,
/// including cache hits, in the same order as the compiled vocal tracks.
#[derive(Clone, Debug)]
pub struct VocalProgress {
    started: std::time::Instant,
    pub elapsed: u64,
    pub ready: usize,
    pub total: usize,
    pub track: usize,
    pub tracks: usize,
    pub name: String,
    pub track_ready: usize,
    pub track_total: usize,
}

impl VocalProgress {
    pub fn new(vocals: &DeskVocals) -> Self {
        let external = vocals.tracks.iter().filter(|t| t.has_external_backend);
        Self {
            started: std::time::Instant::now(),
            elapsed: 0,
            ready: 0,
            total: external.clone().map(|t| t.phrases.len()).sum(),
            track: 0,
            tracks: external.count(),
            name: String::new(),
            track_ready: 0,
            track_total: 0,
        }
    }

    pub fn update(&mut self, vocals: &DeskVocals, track: &str, done: usize) {
        let mut before = 0;
        for (index, tr) in vocals
            .tracks
            .iter()
            .filter(|t| t.has_external_backend)
            .enumerate()
        {
            if tr.track_id == track {
                self.track = index + 1;
                self.name.clone_from(&tr.track_id);
                self.track_total = tr.phrases.len();
                self.track_ready = done.min(self.track_total);
                self.ready = before + self.track_ready;
                return;
            }
            before += tr.phrases.len();
        }
    }

    pub fn tick(&mut self) -> bool {
        let elapsed = self.started.elapsed().as_secs();
        std::mem::replace(&mut self.elapsed, elapsed) != elapsed
    }

    pub fn clock(&self) -> String {
        format!("{}:{:02}", self.elapsed / 60, self.elapsed % 60)
    }

    pub fn detail(&self) -> String {
        if self.track == 0 {
            return format!("Preparing vocals · {}", self.clock());
        }
        if self.ready == self.total {
            return format!(
                "Finishing vocals · {}/{} phrases · {}",
                self.ready,
                self.total,
                self.clock()
            );
        }
        format!(
            "Track {}/{} · {}/{} phrases · {} · {}",
            self.track,
            self.tracks,
            self.track_ready,
            self.track_total,
            self.name,
            self.clock()
        )
    }
}

/// Piece-wide vocal track & lyric index kept in `DeskState`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DeskVocals {
    pub tracks: Vec<DeskVocalTrack>,
    pub has_external_backend: bool,
    pub backend_label: String,
}

impl DeskVocals {
    pub fn has_vocals(&self) -> bool {
        !self.tracks.is_empty()
    }

    pub fn has_lyrics(&self) -> bool {
        self.tracks
            .iter()
            .any(|t| !t.phrases.is_empty() || !t.syllables.is_empty())
    }

    pub fn missing_phrases(&self) -> usize {
        self.tracks.iter().map(DeskVocalTrack::missing_count).sum()
    }

    pub fn total_phrases(&self) -> usize {
        self.tracks.iter().map(|t| t.phrases.len()).sum()
    }

    pub fn track_by_index(&self, track_idx: usize) -> Option<&DeskVocalTrack> {
        self.tracks.iter().find(|t| t.track_idx == track_idx)
    }

    pub fn track_by_node(&self, node_id: NodeId) -> Option<&DeskVocalTrack> {
        self.tracks.iter().find(|t| t.device_node == Some(node_id))
    }

    /// Return the formatted live lyric line at `tick` (lead-over-harmony priority:
    /// iterates vocal tracks in piece order and takes the first active phrase).
    pub fn line_at(&self, tick: ScoreTick) -> Option<String> {
        for tr in &self.tracks {
            if let Some(ph) = tr
                .phrases
                .iter()
                .find(|p| tick >= p.start_tick && tick < p.end_tick && !p.sung_text.is_empty())
            {
                return Some(format!("♪ {}", clip_lyric(&ph.sung_text, LYRIC_CHARS)));
            }
        }
        None
    }

    /// Return the active syllable label on `track_idx` at `tick` (used for subtle emphasis).
    pub fn active_syllable_at(
        &self,
        track_idx: usize,
        tick: ScoreTick,
    ) -> Option<&DeskSyllableLabel> {
        self.track_by_index(track_idx).and_then(|tr| {
            tr.syllables
                .iter()
                .find(|s| tick >= s.at_tick && tick < s.end_tick)
        })
    }
}

fn vocal_mode_label(mode: VocalMode) -> &'static str {
    match mode {
        VocalMode::Melody => "melody",
        VocalMode::Rap => "rap",
        VocalMode::Spoken => "spoken",
        VocalMode::Choir => "choir",
    }
}

/// Extract vocal track metadata, breath-delimited phrases, inline syllable labels, and
/// cache status from a compiled workspace & session topology.
pub fn extract_vocals(plan: &muz_perform::PerformancePlan<'_>) -> DeskVocals {
    let ws = plan.workspace();
    let topo = plan.topology();
    let resolution = VocalBackend::resolve_for_piece(Some(&ws.source.root_dir));
    let (has_external_backend, backend_label) = match &resolution.backend {
        VocalBackend::Builtin => (false, "Built-in formant".to_owned()),
        VocalBackend::Command { program, args, .. } => {
            let script_name = args
                .iter()
                .filter_map(|a| a.to_str())
                .find(|s| s.ends_with(".py") || s.ends_with(".sh"))
                .and_then(|s| std::path::Path::new(s).file_name())
                .and_then(|s| s.to_str());
            let name = script_name
                .or_else(|| program.file_name().and_then(|s| s.to_str()))
                .unwrap_or("external")
                .to_owned();
            (true, name)
        }
    };
    let cache = VocalCache::open_default_configured().ok();

    let dev_by_id: BTreeMap<NodeId, _> = topo.devices.iter().map(|d| (d.node_id, d)).collect();
    let mut tracks = Vec::new();

    for (ti, tr) in topo.tracks.iter().enumerate() {
        let Some(part_id) = tr.part_id.as_deref() else {
            continue;
        };
        let Some(part) = ws.parts.get(part_id) else {
            continue;
        };
        let dev = tr
            .instrument_node
            .and_then(|nid| dev_by_id.get(&nid).copied());
        let is_vocal_device = dev.is_some_and(|d| d.spec.category == DeviceCategory::VocalSynth);
        let has_part_syllables = !part.score.syllables.is_empty();
        if !is_vocal_device && !has_part_syllables {
            continue;
        }

        let distinct_voices = ws.distinct_vocal_voices(part_id);
        let (voice, mode) = match dev
            .map(|d| &d.voice_mode)
            .filter(|vm| matches!(vm, VoiceMode::Vocal { .. }))
            .unwrap_or(&part.voice_mode)
        {
            VoiceMode::Vocal { voice, mode } => (
                if !distinct_voices.is_empty() {
                    distinct_voices.join(", ")
                } else if voice.is_empty() {
                    "default".to_owned()
                } else {
                    voice.clone()
                },
                vocal_mode_label(*mode).to_owned(),
            ),
            _ => (
                if !distinct_voices.is_empty() {
                    distinct_voices.join(", ")
                } else {
                    dev.and_then(|d| d.asset_path.clone())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "default".to_owned())
                },
                "melody".to_owned(),
            ),
        };

        // 1. Build inline syllable labels anchored to their voicing pitch & tick span.
        let mut note_pitch_by_start: BTreeMap<i64, f32> = BTreeMap::new();
        for ev in &part.score.events {
            let ScoreEvent::Voicing { at, tones, .. } = ev;
            if let Some(first_tone) = tones.first() {
                let midi = resolve_pitch(&first_tone.pitch, part_id, *at, &topo.spine)
                    .unwrap_or(60.0) as f32;
                note_pitch_by_start.entry(at.0).or_insert(midi);
            }
        }
        let mut syllables = Vec::with_capacity(part.score.syllables.len());
        for syl in &part.score.syllables {
            let label = if !syl.text.is_empty() {
                syl.text.clone()
            } else {
                syl.nucleus_vowel.to_ascii_lowercase()
            };
            if label.is_empty() {
                continue;
            }
            let midi = note_pitch_by_start
                .get(&syl.span.start.0)
                .copied()
                .unwrap_or(64.0);
            // Melisma detection: multiple voicing events inside this single syllable span
            let covered_notes = part
                .score
                .events
                .iter()
                .filter(|ev| match ev {
                    ScoreEvent::Voicing { at, .. } => *at >= syl.span.start && *at < syl.span.end,
                })
                .count();
            syllables.push(DeskSyllableLabel {
                at_tick: syl.span.start,
                end_tick: syl.span.end,
                midi,
                text: label,
                melisma: covered_notes > 1,
            });
        }

        // 2. Check expression metadata on this part
        let perf = &part.performance;
        let has_any_expr = perf
            .tone_meta
            .values()
            .any(|m| !m.express.is_empty() || m.bend_semitones.is_some());

        // 3. Build breath-delimited phrases (uses vocal_runner's canonical phrase plan so
        //    cache status always reflects the shared VocalCache — even offline when cached
        //    external phrases are present on disk).
        let mut phrases: Vec<DeskVocalPhrase> = Vec::new();
        if is_vocal_device
            && let Some(version) = plan.track(&tr.track_id)
            && let Ok(performed) = version.performed()
            && let Ok(reqs) = build_vocal_synth_requests_for_track(
                ws,
                part_id,
                dev,
                &performed.tones,
                DEFAULT_SAMPLE_RATE,
                topo,
            )
        {
            for req in &reqs {
                if let Ok(planned) = plan_vocal_phrases_for_piece(req, Some(&ws.source.root_dir)) {
                    for ph in planned {
                        let sr = ph.request.sample_rate.max(1) as f64;
                        let start_s = ph.start_frame as f64 / sr;
                        let dur_s = (ph.request.total_frames as f64 / sr).max(0.05);
                        let end_s = start_s + dur_s;
                        let start_s = start_s.max(0.0);
                        let start_tick = seconds_to_tick_approx(&topo.spine, start_s);
                        let end_tick = seconds_to_tick_approx(&topo.spine, end_s);
                        let raw_text: String = ph
                            .request
                            .notes
                            .iter()
                            .map(|n| n.lyric.trim())
                            .filter(|s| !s.is_empty())
                            .collect::<Vec<_>>()
                            .join(" ");
                        let sung_text = sung(&raw_text);
                        let hit = cache
                            .as_ref()
                            .is_some_and(|c| c.has_phrase_hit(&ph.request));
                        let cached = has_external_backend && hit;
                        phrases.push(DeskVocalPhrase {
                            start_tick,
                            end_tick,
                            start_s,
                            dur_s: (end_s - start_s).max(0.05),
                            text: raw_text,
                            sung_text,
                            cached,
                            has_expr: has_any_expr,
                        });
                    }
                }
            }
            phrases.sort_by_key(|p| p.start_tick);
        }

        // Fallback / builtin phrase grouping directly from `syllables` (works for both
        // `vocal.synth` builtin formant AND any melodic part carrying `lyrics "..."`!).
        if phrases.is_empty() && !syllables.is_empty() {
            let mut cur_start_tick = syllables[0].at_tick;
            let mut cur_end_tick = syllables[0].end_tick;
            let mut cur_start_s = topo.spine.ticks_to_seconds(cur_start_tick).0;
            let mut cur_end_s = topo.spine.ticks_to_seconds(cur_end_tick).0;
            let mut cur_words: Vec<String> = vec![syllables[0].text.clone()];

            for syl in syllables.iter().skip(1) {
                let s0 = topo.spine.ticks_to_seconds(syl.at_tick).0;
                let s1 = topo.spine.ticks_to_seconds(syl.end_tick).0;
                let gap = s0 - cur_end_s;
                let span_s = s1 - cur_start_s;
                if gap >= PHRASE_GAP_SECS || span_s > MAX_PHRASE_SECS {
                    let raw = cur_words.join(" ");
                    let joined = sung(&raw);
                    phrases.push(DeskVocalPhrase {
                        start_tick: cur_start_tick,
                        end_tick: cur_end_tick,
                        start_s: cur_start_s,
                        dur_s: (cur_end_s - cur_start_s).max(0.05),
                        text: raw,
                        sung_text: joined,
                        cached: false,
                        has_expr: has_any_expr,
                    });
                    cur_start_tick = syl.at_tick;
                    cur_end_tick = syl.end_tick;
                    cur_start_s = s0;
                    cur_end_s = s1;
                    cur_words = vec![syl.text.clone()];
                } else {
                    cur_end_tick = cur_end_tick.max(syl.end_tick);
                    cur_end_s = cur_end_s.max(s1);
                    cur_words.push(syl.text.clone());
                }
            }
            let raw = cur_words.join(" ");
            let joined = sung(&raw);
            phrases.push(DeskVocalPhrase {
                start_tick: cur_start_tick,
                end_tick: cur_end_tick,
                start_s: cur_start_s,
                dur_s: (cur_end_s - cur_start_s).max(0.05),
                text: raw,
                sung_text: joined,
                cached: false,
                has_expr: has_any_expr,
            });
        }

        tracks.push(DeskVocalTrack {
            track_idx: ti,
            track_id: tr.track_id.clone(),
            part_id: part_id.to_owned(),
            device_node: tr.instrument_node,
            voice,
            mode,
            backend_label: if is_vocal_device {
                backend_label.clone()
            } else {
                "Lyrics only".to_owned()
            },
            has_external_backend: has_external_backend && is_vocal_device,
            phrases,
            syllables,
        });
    }

    DeskVocals {
        tracks,
        has_external_backend,
        backend_label,
    }
}

fn seconds_to_tick_approx(spine: &muz_types::FormSpine, target_s: f64) -> ScoreTick {
    let end_tick = spine
        .sections
        .last()
        .map_or(ScoreTick::ZERO, |s| s.span.end);
    if target_s <= 0.0 || end_tick.0 <= 0 {
        return ScoreTick::ZERO;
    }
    // Binary search on monotonic ticks_to_seconds (exact across ramps & piecewise tempo maps)
    let mut lo = 0i64;
    let mut hi = end_tick.0;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if spine.ticks_to_seconds(ScoreTick(mid)).0 < target_s {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    ScoreTick(lo)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sung_joins_hyphenated_syllables_and_clips_cleanly() {
        assert_eq!(sung("wa- ter falls be- -hind"), "water falls behind");
        assert_eq!(sung("hold the light"), "hold the light");
        assert_eq!(clip_lyric("short line", 44), "short line");
        let clipped = clip_lyric(
            "a very long sung lyric phrase that exceeds twenty chars",
            20,
        );
        assert!(clipped.ends_with('…'));
        assert!(clipped.chars().count() <= 20);
    }

    #[test]
    fn extract_vocals_preserves_multi_section_voices() {
        let src = r#"piece desk_multi_voice
meter 4/4
tempo 120bpm
key C major
form verse:1 chorus:1
harmony verse = | Cmaj7 |
harmony chorus = | G7 |

part lead_vox in verse : Vocal(voice = "alto_warm", mode = Melody) {
  score { | c5:h d5:h | }
  lyrics "hold on"
}

part lead_vox in chorus : Vocal(voice = "tenor_bright", mode = Melody) {
  score { | g5:h a5:h | }
  lyrics "fly high"
}

track vocal = lead_vox -> vocal.synth() -> master
"#;
        let ws = muz_score::compile_source_str("desk_multi_voice.mz", src).unwrap();
        let extracted = extract_vocals(&muz_perform::PerformancePlan::new(&ws, &ws.topology));
        assert_eq!(extracted.tracks.len(), 1);
        assert_eq!(extracted.tracks[0].voice, "alto_warm, tenor_bright");
        let mut track = extracted.tracks[0].clone();
        track.backend_label = "Built-in formant".into();
        track.has_external_backend = false;
        assert_eq!(track.status_summary(), "Built-in formant");
        assert_eq!(track.missing_count(), 0);
        track.has_external_backend = true;
        for ph in &mut track.phrases {
            ph.cached = false;
        }
        assert!(track.status_summary().contains("Built-in preview"));
        track.phrases[0].cached = true;
        assert!(track.status_summary().contains("1 cached"));
    }

    const SHARED_CACHE_CHILD_ENV: &str = "MZ_DESK_TEST_SHARED_VOCAL_DIR";

    #[test]
    fn desk_shares_piece_local_vocals_json_and_cache_with_cli_child() {
        let Ok(root) = std::env::var(SHARED_CACHE_CHILD_ENV) else {
            return;
        };
        let piece_dir = std::path::PathBuf::from(root);
        let ws = muz_score::compile_target(&piece_dir.join("piece.mz")).unwrap();

        // 1. Before synthesis: desk discovers piece-local backend and sees uncached phrases.
        let before = extract_vocals(&muz_perform::PerformancePlan::new(&ws, &ws.topology));
        assert!(before.has_external_backend);
        assert_eq!(before.backend_label, "worker.sh");
        assert!(before.total_phrases() >= 1);
        assert_eq!(before.missing_phrases(), before.total_phrases());

        // 2. Simulate CLI (`mz vocals` / `mz render`) building canonical requests & synthesizing.
        let part = ws.parts.get("lead_vox").unwrap();
        let dev = ws
            .topology
            .devices
            .iter()
            .find(|d| d.spec.category == DeviceCategory::VocalSynth);
        let performed =
            lower_part_performed(&part.score, Some(&part.performance), &ws.topology.spine).unwrap();
        let (reqs, _) = muz_workspace::build_vocal_synth_requests_canonical(
            &ws,
            "lead_vox",
            dev,
            &performed.tones,
            &ws.topology,
        )
        .unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].cfg, Some(3.9));
        assert_eq!(reqs[0].seed, Some(77));
        assert!(
            reqs[0]
                .prompt_wav
                .as_deref()
                .is_some_and(|p| p.ends_with("prompts/custom.wav"))
        );

        let (out, _) = muz_plugins::synthesize_vocals_resolved_for_piece(
            &reqs[0],
            Some(&ws.source.root_dir),
            None,
            false,
        )
        .unwrap();
        assert_eq!(out.source, muz_plugins::VocalSource::ExternalBackend);

        // 3. Now desk inspects the exact same piece with NO env overrides: 100% cache hit!
        let after = extract_vocals(&muz_perform::PerformancePlan::new(&ws, &ws.topology));
        assert!(after.has_external_backend);
        assert_eq!(after.missing_phrases(), 0);
        assert_eq!(after.tracks[0].cached_count(), after.total_phrases());

        // 4. Live desk preview loader returns cached external audio without spawning the worker.
        let preview = muz_plugins::synthesize_vocals_cached_or_preview_for_piece(
            &reqs[0],
            Some(&ws.source.root_dir),
            None,
        )
        .unwrap();
        assert_eq!(preview.source, muz_plugins::VocalSource::ExternalBackend);
        assert!(preview.cache_hit);

        // The same job path used by Desk counts a hit without a second render.
        let plan = muz_perform::PerformancePlan::new(&ws, &ws.topology);
        let mut progress = VocalProgress::new(&after);
        let mut updates = Vec::new();
        let count = crate::engine::synthesize_workspace_vocals_offline(
            &plan,
            false,
            &std::sync::atomic::AtomicBool::new(false),
            |track, done| {
                progress.update(&after, track, done);
                updates.push(progress.ready);
            },
        )
        .unwrap();
        assert_eq!(count, 1);
        assert_eq!(updates, [0, after.total_phrases()]);
        assert_eq!(progress.ready, progress.total);
        assert_eq!(progress.tracks, 1);
    }

    #[test]
    fn desk_shares_piece_local_vocals_json_and_cache_with_cli() {
        let dir = tempfile::tempdir().unwrap();
        let piece_dir = dir.path().join("piece");
        let cache_dir = dir.path().join("shared_cache");
        let xdg_cfg = dir.path().join("empty_xdg");
        std::fs::create_dir_all(piece_dir.join("prompts")).unwrap();
        std::fs::create_dir_all(&cache_dir).unwrap();
        std::fs::create_dir_all(&xdg_cfg).unwrap();

        // Write a tiny valid 48 kHz mono float WAV for the mock worker to copy.
        let sample_wav = piece_dir.join("sample.wav");
        {
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: 48_000,
                bits_per_sample: 32,
                sample_format: hound::SampleFormat::Float,
            };
            let mut w = hound::WavWriter::create(&sample_wav, spec).unwrap();
            for i in 0..4_800 {
                w.write_sample(((i as f32) * 0.05).sin() * 0.25).unwrap();
            }
            w.finalize().unwrap();
        }
        std::fs::write(piece_dir.join("prompts/custom.wav"), b"prompt").unwrap();

        let worker = piece_dir.join("worker.sh");
        std::fs::write(
            &worker,
            format!(
                r#"#!/bin/sh
line=$(cat)
echo run >> "{calls}"
printf '%s' "$line" | grep -o '"output_path":"[^"]*"' | cut -d'"' -f4 |
while read -r out; do cp "{wav}" "$out"; done
ids=$(printf '%s' "$line" | grep -o '"id":"[^"]*"' | cut -d'"' -f4 | sed 's/.*/"&"/' | paste -sd, -)
printf '{{"ok":true,"protocol":3,"rendered":[%s]}}\n' "$ids"
"#,
                calls = piece_dir.join("calls.log").display(),
                wav = sample_wav.display(),
            ),
        )
        .unwrap();

        std::fs::write(
            piece_dir.join("vocals.json"),
            r#"{
                "backends": {
                    "soulx": { "command": ["/bin/sh", "./worker.sh"] }
                },
                "default_prompt_dir": "./prompts",
                "voices": {
                    "piece_lead": {
                        "prompt_wav": "custom.wav",
                        "prompt_text": "hello",
                        "control": "score",
                        "cfg": 3.9,
                        "steps": 44,
                        "seed": 77
                    }
                }
            }"#,
        )
        .unwrap();

        std::fs::write(
            piece_dir.join("piece.mz"),
            r#"piece shared_vocal_cache_demo
meter 4/4
tempo 120bpm
key C major
form verse:1
harmony verse = | Cmaj7 |

part lead_vox in verse : Vocal(voice = "piece_lead", mode = Melody) {
  score { | c5:h d5:h | }
  lyrics "hold on"
}

track vocal = lead_vox -> vocal.synth() -> master
"#,
        )
        .unwrap();

        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "vocals::tests::desk_shares_piece_local_vocals_json_and_cache_with_cli_child",
                "--nocapture",
            ])
            .env(SHARED_CACHE_CHILD_ENV, &piece_dir)
            .env("MZ_VOCAL_CACHE_DIR", &cache_dir)
            .env("XDG_CONFIG_HOME", &xdg_cfg)
            .env_remove("MZ_VOCAL_BACKEND")
            .env_remove("MZ_VOCAL_CONFIG")
            .status()
            .unwrap();
        assert!(status.success(), "shared cache child test failed");
        let calls = std::fs::read_to_string(piece_dir.join("calls.log")).unwrap();
        assert_eq!(
            calls.lines().count(),
            1,
            "worker must only run once: {calls}"
        );
    }
}
