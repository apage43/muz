//! Canonical vocal synthesis request construction shared by `mz` CLI and `mz desk`.
//!
//! Having a single implementation guarantees that `mz vocals`, `mz render`, `mz stems`,
//! and `mz desk` always resolve the exact same piece-local/global `vocals.json`, build
//! bit-identical 48 kHz `VocalSynthRequest` payloads, and hit the exact same shared
//! `VocalCache` phrase keys.

use anyhow::Result;
use muz_perform::PerformedTone;
use muz_plugins::resolve_voice_config_for_piece;
use muz_proto::{VocalNoteSegment, VocalSynthRequest};
use muz_score::{
    CompiledWorkspace, ExpressCurve, PerformModifier, TonePerformanceMeta, resolve_relative_asset,
};
use muz_types::{DeviceInstanceSpec, SessionTopology, VoiceMode};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Canonical vocal synthesis & cache sample rate shared by CLI renders and `mz desk`.
pub const CANONICAL_VOCAL_SAMPLE_RATE: u32 = 48_000;
/// Default piece tail (seconds) when the `FormSpine` does not declare an explicit `tail`.
pub const CANONICAL_VOCAL_TAIL_SECONDS: f64 = 4.5;

pub const DEFAULT_VOCAL_VIBRATO_RATE_HZ: f32 = 5.4;
pub const DEFAULT_VOCAL_VIBRATO_DEPTH_CENTS: f32 = 28.0;
pub const DEFAULT_VOCAL_VIBRATO_DELAY_S: f32 = 0.20;

/// Explicit non-negative `tail` declared on `topo.spine`, if any.
pub fn explicit_tail_seconds(topo: &SessionTopology) -> Option<f64> {
    topo.spine.tail_s.filter(|t| t.is_finite() && *t >= 0.0)
}

/// Song end frame (excluding tail) at `sample_rate`.
pub fn vocal_song_end_frame(topo: &SessionTopology, sample_rate: u32) -> u64 {
    muz_graph::form_end_frame(&topo.spine, sample_rate)
}

/// Canonical total frame length for a vocal track across `mz` CLI and `mz desk`.
pub fn vocal_piece_frames(topo: &SessionTopology, sample_rate: u32) -> u64 {
    let tail_s = explicit_tail_seconds(topo).unwrap_or(CANONICAL_VOCAL_TAIL_SECONDS);
    vocal_song_end_frame(topo, sample_rate)
        .saturating_add((tail_s * f64::from(sample_rate)).round() as u64)
        .max(256)
}

fn expand_user_path(root_dir: &Path, raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME").map(PathBuf::from)
    {
        return home.join(rest).to_string_lossy().into_owned();
    }
    resolve_relative_asset(root_dir, trimmed)
}

fn extract_tone_scoop_fall(
    meta: Option<&TonePerformanceMeta>,
    default_scoop: f32,
    default_fall: f32,
) -> (f32, f32) {
    let mut scoop = default_scoop;
    let mut fall = default_fall;
    if let Some(m) = meta {
        if let Some(c) = m.express.get("scoop_cents") {
            scoop = c.sample(0.0);
        } else if let Some(ExpressCurve::Piecewise(pts)) = m.express.get("tuning")
            && pts.len() >= 2
            && pts[0].0 <= 0.05
            && pts[0].1.abs() > 1e-4
            && pts[1].1.abs() <= 1e-4
        {
            scoop = pts[0].1 * 100.0;
        } else if let Some(st) = m.bend_semitones
            && st.abs() > 1e-4
        {
            scoop = st * 100.0;
        }

        if let Some(c) = m.express.get("fall_cents") {
            fall = c.sample(1.0);
        } else if let Some(ExpressCurve::Piecewise(pts)) = m.express.get("tuning")
            && pts.len() >= 2
        {
            let last = pts[pts.len() - 1];
            let prev = pts[pts.len() - 2];
            if last.0 >= 0.95 && last.1.abs() > 1e-4 && prev.1.abs() <= 1e-4 {
                fall = last.1 * 100.0;
            }
        }
    }
    (scoop, fall)
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct VocalGroupKey {
    voice_id: String,
    prompt_wav: Option<String>,
    prompt_text: Option<String>,
    control_mode: Option<String>,
    cfg_bits: Option<u32>,
    steps: Option<u32>,
    seed: Option<u64>,
    phrase_gap_bits: Option<u64>,
    depends: Vec<String>,
}

/// Builds canonical 48 kHz vocal synthesis requests for `part_id`, returning both
/// the requests and their shared `total_frames` length.
pub fn build_vocal_synth_requests_canonical(
    ws: &CompiledWorkspace,
    part_id: &str,
    dev: Option<&DeviceInstanceSpec>,
    tones: &[PerformedTone],
    topo: &SessionTopology,
) -> Result<(Vec<VocalSynthRequest>, u64)> {
    let total_frames = vocal_piece_frames(topo, CANONICAL_VOCAL_SAMPLE_RATE);
    let reqs = build_vocal_synth_requests(
        ws,
        part_id,
        dev,
        tones,
        CANONICAL_VOCAL_SAMPLE_RATE,
        total_frames,
    )?;
    Ok((reqs, total_frames))
}

/// Builds a single vocal synthesis request (first voice group or an empty request).
pub fn build_vocal_synth_request(
    ws: &CompiledWorkspace,
    part_id: &str,
    dev: Option<&DeviceInstanceSpec>,
    tones: &[PerformedTone],
    sample_rate: u32,
    total_frames: u64,
) -> Result<VocalSynthRequest> {
    let mut reqs = build_vocal_synth_requests(ws, part_id, dev, tones, sample_rate, total_frames)?;
    if let Some(first) = reqs.drain(..).next() {
        Ok(first)
    } else {
        let voice_id = ws
            .distinct_vocal_voices(part_id)
            .into_iter()
            .next()
            .unwrap_or_else(|| "default_vocal".to_owned());
        build_single_vocal_request(
            &voice_id,
            Vec::new(),
            sample_rate,
            total_frames,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Vec::new(),
        )
    }
}

/// Builds per-voice-group [`VocalSynthRequest`] payloads for `part_id`, honoring
/// piece-local `<ws.source.root_dir>/{vocals,voices}.json` before user global config.
pub fn build_vocal_synth_requests(
    ws: &CompiledWorkspace,
    part_id: &str,
    dev: Option<&DeviceInstanceSpec>,
    tones: &[PerformedTone],
    sample_rate: u32,
    total_frames: u64,
) -> Result<Vec<VocalSynthRequest>> {
    let part = ws.parts.get(part_id);
    let perf = part.map(|p| &p.performance);
    let dev_opts = dev.and_then(|d| ws.device_vocal_opts.get(&d.node_id));
    let section_modes = part.map(|p| &p.section_voices);
    let has_section_modes = section_modes.is_some_and(|list| !list.is_empty());
    let unsectioned_part_vibrato = (!has_section_modes)
        .then(|| {
            perf.and_then(|p| {
                p.all_modifiers().rev().find_map(|m| match m {
                    PerformModifier::Vibrato {
                        rate_hz,
                        depth_cents,
                        delay_s,
                    } => Some((*rate_hz as f32, *depth_cents as f32, *delay_s as f32)),
                    _ => None,
                })
            })
        })
        .flatten();

    let mut prev_by_id = BTreeMap::new();
    for t in tones {
        prev_by_id.insert(t.tone_id, t.pitch_midi);
    }

    let mut group_order: Vec<VocalGroupKey> = Vec::new();
    let mut group_notes: BTreeMap<VocalGroupKey, Vec<VocalNoteSegment>> = BTreeMap::new();

    for t in tones {
        let mut eff_opts = dev_opts.cloned().unwrap_or_default();
        if let Some((rate, depth, delay)) = unsectioned_part_vibrato {
            eff_opts.vibrato_rate_hz = Some(rate);
            eff_opts.vibrato_depth_cents = Some(depth);
            eff_opts.vibrato_delay_s = Some(delay);
        }
        let sec_vm = ws.section_voice_mode_at(part_id, t.tick_span.start);
        if let Some(modes) = section_modes {
            let mut covering: Vec<_> = modes
                .iter()
                .filter(|svm| {
                    t.tick_span.start >= svm.span.start && t.tick_span.start < svm.span.end
                })
                .collect();
            // Merge wider section spans before narrower bar-range overrides so overrides win.
            covering.sort_by(|a, b| {
                (b.span.end.0 - b.span.start.0).cmp(&(a.span.end.0 - a.span.start.0))
            });
            for svm in covering {
                eff_opts.merge_from(&svm.synth_opts);
            }
        }

        let voice_id = sec_vm
            .and_then(|svm| match &svm.voice_mode {
                VoiceMode::Vocal { voice, .. } if !voice.is_empty() => Some(voice.as_str()),
                _ => None,
            })
            .or_else(|| eff_opts.voice.as_deref().filter(|s| !s.is_empty()))
            .or_else(|| match part.map(|p| &p.voice_mode) {
                Some(VoiceMode::Vocal { voice, .. }) if !voice.is_empty() => Some(voice.as_str()),
                _ => None,
            })
            .or_else(|| {
                dev.and_then(|d| match &d.voice_mode {
                    VoiceMode::Vocal { voice, .. } if !voice.is_empty() => Some(voice.as_str()),
                    _ => None,
                })
            })
            .unwrap_or("default_vocal")
            .to_owned();

        let meta = perf.and_then(|p| p.tone_meta.get(&t.tone_id));
        // A note's own vocal fields (`control`, `prompt`, `seed`, `take`) override the
        // device and section options.
        if let Some(vocal) = meta.map(|m| &m.vocal) {
            if let Some(control) = vocal.control {
                eff_opts.control_mode = Some(control.as_str().to_owned());
            }
            if let Some(prompt) = &vocal.prompt {
                eff_opts.prompt_wav = Some(prompt.clone());
            }
            if let Some(seed) = vocal.seed {
                eff_opts.seed = Some(seed);
            }
            if vocal.take.is_some() {
                eff_opts.take = vocal.take;
            }
        }

        let voice_cfg = resolve_voice_config_for_piece(&voice_id, Some(&ws.source.root_dir))?;
        let (prompt_wav, prompt_text) = match eff_opts.prompt_wav.as_deref() {
            Some(raw) => (
                Some(expand_user_path(&ws.source.root_dir, raw)),
                eff_opts.prompt_text.clone(),
            ),
            None => match voice_cfg.as_ref() {
                Some(cfg) => {
                    let text = match eff_opts.prompt_text.as_deref() {
                        Some(explicit) if explicit != "ah" => Some(explicit.to_owned()),
                        other => cfg.prompt_text.clone().or_else(|| other.map(str::to_owned)),
                    };
                    (Some(cfg.prompt_wav.clone()), text)
                }
                None => (None, eff_opts.prompt_text.clone()),
            },
        };
        let control_mode = eff_opts
            .control_mode
            .or_else(|| voice_cfg.as_ref().and_then(|c| c.control_mode.clone()));
        let cfg_val = eff_opts
            .cfg
            .or_else(|| voice_cfg.as_ref().and_then(|c| c.cfg));
        let steps = eff_opts
            .steps
            .or_else(|| voice_cfg.as_ref().and_then(|c| c.steps));
        let seed = eff_opts
            .seed
            .or_else(|| voice_cfg.as_ref().and_then(|c| c.seed));
        let phrase_gap_s = eff_opts
            .phrase_gap_s
            .or_else(|| voice_cfg.as_ref().and_then(|c| c.phrase_gap_s));
        // Files named by the voice's profile and by the score both count.
        let depends = (voice_cfg.iter().flat_map(|c| &c.depends))
            .map(|path| path.to_string_lossy().into_owned())
            .chain(eff_opts.depends.iter().flatten().map(|raw| {
                let path = expand_user_path(&ws.source.root_dir, raw);
                // A missing file is reported where it was looked for.
                (ws.source.root_dir.join(path).to_string_lossy()).into_owned()
            }))
            .collect();

        let vibrato_rate_hz = eff_opts
            .vibrato_rate_hz
            .unwrap_or(DEFAULT_VOCAL_VIBRATO_RATE_HZ);
        let vibrato_depth_cents = eff_opts
            .vibrato_depth_cents
            .unwrap_or(DEFAULT_VOCAL_VIBRATO_DEPTH_CENTS);
        let vibrato_delay_s = eff_opts
            .vibrato_delay_s
            .unwrap_or(DEFAULT_VOCAL_VIBRATO_DELAY_S);

        let (scoop_cents, fall_cents) = extract_tone_scoop_fall(
            meta,
            eff_opts.scoop_cents.unwrap_or(0.0),
            eff_opts.fall_cents.unwrap_or(0.0),
        );

        let (glide_from_midi, glide_s) = match t.tie_from {
            Some(tf) => (prev_by_id.get(&tf.prev_tone).copied(), tf.glide.0),
            None => (None, 0.0),
        };
        let seg = VocalNoteSegment {
            tone_id: Some(t.tone_id.0),
            onset_s: t.onset.0,
            release_s: t.release.0,
            pitch_midi: t.pitch_midi,
            glide_from_midi,
            glide_s,
            phones: if t.phones.is_empty() {
                vec!["AH1".to_owned()]
            } else {
                t.phones.clone()
            },
            vibrato_rate_hz,
            vibrato_depth_cents,
            vibrato_delay_s,
            velocity: t.velocity,
            lyric: t.lyric.clone(),
            slur: t.tie_from.is_some(),
            scoop_cents,
            fall_cents,
            // Kept per note: a pickup sung before the section that names the
            // take stays in its phrase.
            take: eff_opts.take,
        };

        let key = VocalGroupKey {
            voice_id,
            prompt_wav,
            prompt_text,
            control_mode,
            cfg_bits: cfg_val.map(f32::to_bits),
            steps,
            seed,
            phrase_gap_bits: phrase_gap_s.map(f64::to_bits),
            depends,
        };
        if !group_notes.contains_key(&key) {
            group_order.push(key.clone());
        }
        group_notes.entry(key).or_default().push(seg);
    }

    let mut requests = Vec::with_capacity(group_order.len());
    for key in group_order {
        let notes = group_notes.remove(&key).unwrap_or_default();
        requests.push(build_single_vocal_request(
            &key.voice_id,
            notes,
            sample_rate,
            total_frames,
            key.prompt_wav,
            key.prompt_text,
            key.control_mode,
            key.cfg_bits.map(f32::from_bits),
            key.steps,
            key.seed,
            key.phrase_gap_bits.map(f64::from_bits),
            key.depends,
        )?);
    }
    Ok(requests)
}

#[allow(clippy::too_many_arguments)]
fn build_single_vocal_request(
    voice_id: &str,
    notes: Vec<VocalNoteSegment>,
    sample_rate: u32,
    total_frames: u64,
    prompt_wav: Option<String>,
    prompt_text: Option<String>,
    control_mode: Option<String>,
    cfg: Option<f32>,
    steps: Option<u32>,
    seed: Option<u64>,
    phrase_gap_s: Option<f64>,
    depends: Vec<String>,
) -> Result<VocalSynthRequest> {
    let mut hasher = Sha256::new();
    hasher.update(voice_id.as_bytes());
    hasher.update(sample_rate.to_le_bytes());
    hasher.update(total_frames.to_le_bytes());
    hasher.update(serde_json::to_vec(&prompt_wav)?);
    hasher.update(serde_json::to_vec(&prompt_text)?);
    hasher.update(serde_json::to_vec(&control_mode)?);
    hasher.update(serde_json::to_vec(&cfg)?);
    hasher.update(serde_json::to_vec(&steps)?);
    hasher.update(serde_json::to_vec(&seed)?);
    hasher.update(serde_json::to_vec(&phrase_gap_s)?);
    // Not `depends`: the built-in voice seeds its noise with this digest and reads none
    // of those files. Phrase keys of an external backend hash their content.
    hasher.update(serde_json::to_vec(&notes)?);
    let request_digest = format!("{:x}", hasher.finalize());

    Ok(VocalSynthRequest {
        request_digest,
        voice_id: voice_id.to_owned(),
        sample_rate,
        total_frames,
        notes,
        prompt_wav,
        prompt_text,
        control_mode,
        cfg,
        steps,
        seed,
        phrase_gap_s,
        depends,
    })
}
