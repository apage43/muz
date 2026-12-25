//! `mz vocals`: synthesize (or warm the caches of) every vocal part of a
//! piece through the configured vocal backend, one WAV per part.

use crate::cli_render::{emit_render_warnings, render_error};
use crate::compile_or_report;
use crate::errors::compile_failed;
use anyhow::Result;
use muz_kernels::write_wav_stereo;
use muz_perform::PerformancePlan;
use muz_render::{VocalFallback, VocalPolicy, synthesize_vocal_part};
use muz_types::{DeviceCategory, DeviceInstanceSpec, NodeId, VoiceMode};
use muz_workspace::{CANONICAL_VOCAL_SAMPLE_RATE, build_vocal_synth_requests, vocal_piece_frames};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// `mz vocals` arguments.
#[derive(Debug, clap::Args)]
pub(crate) struct VocalsCmd {
    /// Path to a `.mz` piece file or piece directory
    path: PathBuf,
    /// Output directory for synthesized vocal WAVs (default: `<piece_root>/vocals`)
    #[arg(short, long)]
    out_dir: Option<PathBuf>,
    /// Select one vocal track, writing <track>.wav instead of <part>.wav
    #[arg(long)]
    track: Option<String>,
    /// Sing every phrase again through the vocal backend instead of reading the vocal
    /// cache (`--fresh-vocals` on `mz render`)
    #[arg(long)]
    fresh: bool,
}

/// `mz vocals`.
pub(crate) fn run(cmd: VocalsCmd) -> Result<()> {
    crate::cli_output::report(run_vocals(
        &cmd.path,
        cmd.out_dir.as_deref(),
        cmd.fresh,
        cmd.track.as_deref(),
    )?)
}

pub fn run_vocals(
    path: &Path,
    out_dir: Option<&Path>,
    fresh: bool,
    track: Option<&str>,
) -> Result<String> {
    let ws = compile_or_report(path)?;
    let vocals_dir = out_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(|| ws.source.root_dir.join("vocals"));
    let plan = PerformancePlan::new(&ws, &ws.topology);

    let total_frames = vocal_piece_frames(&ws.topology, CANONICAL_VOCAL_SAMPLE_RATE);

    let dev_by_id: BTreeMap<NodeId, &DeviceInstanceSpec> =
        ws.topology.devices.iter().map(|d| (d.node_id, d)).collect();
    // Select vocal devices before touching the backend. A mix layer using
    // another instrument must never shadow a singer on the same part.
    let mut singers = BTreeMap::<&str, BTreeMap<&str, &DeviceInstanceSpec>>::new();
    for tr in &ws.topology.tracks {
        if let Some(pid) = tr.part_id.as_deref()
            && let Some(dev) = tr
                .instrument_node
                .and_then(|nid| dev_by_id.get(&nid).copied())
            && dev.spec.category == DeviceCategory::VocalSynth
            && track.is_none_or(|id| id == tr.track_id)
        {
            singers.entry(pid).or_default().insert(&tr.track_id, dev);
        }
    }
    if let Some(id) = track
        && singers.is_empty()
    {
        anyhow::bail!("no vocal track named `{id}`");
    }
    for (part, layers) in &singers {
        if layers.len() > 1 {
            let names = layers.keys().copied().collect::<Vec<_>>().join(", ");
            anyhow::bail!(
                "part `{part}` has several vocal tracks ({names}). Select one with --track"
            );
        }
    }
    std::fs::create_dir_all(&vocals_dir)?;
    let mut rendered_count = 0usize;
    for (part_id, part) in &ws.parts {
        let singer = singers
            .get(part_id.as_str())
            .and_then(|s| s.first_key_value());
        if track.is_some() && singer.is_none() {
            continue;
        }
        let dev = singer.map(|(_, dev)| *dev);
        let is_vocal_part = matches!(part.voice_mode, VoiceMode::Vocal { .. })
            || part
                .section_voices
                .iter()
                .any(|s| matches!(s.voice_mode, VoiceMode::Vocal { .. }))
            || dev.is_some()
            || !part.score.syllables.is_empty();
        if !is_vocal_part {
            continue;
        }
        let version = match singer {
            Some((id, _)) => plan.track(id),
            None => plan.generic(part_id),
        }
        .expect("compiled vocal part");
        let performed = version.performed().map_err(|e| {
            compile_failed(format!("failed to perform vocal part `{part_id}`: {e}"))
        })?;
        let has_lyrics = performed.tones.iter().any(|t| !t.lyric.trim().is_empty())
            || !part.score.syllables.is_empty();
        let reqs = build_vocal_synth_requests(
            &ws,
            part_id,
            dev,
            &performed.tones,
            CANONICAL_VOCAL_SAMPLE_RATE,
            total_frames,
        )?;
        let policy = VocalPolicy {
            fresh,
            fallback: VocalFallback::Error,
            ..Default::default()
        };
        let (out, warnings) = synthesize_vocal_part(
            part_id,
            Some(&ws.source.root_dir),
            &reqs,
            has_lyrics,
            &policy,
            CANONICAL_VOCAL_SAMPLE_RATE,
            total_frames,
            None,
        )
        .map_err(render_error)?;
        emit_render_warnings(&warnings);
        let wav_path = vocals_dir.join(format!("{}.wav", track.unwrap_or(part_id)));
        write_wav_stereo(&wav_path, out.sample_rate, &out.left, &out.right)?;
        rendered_count += 1;
    }

    Ok(format!(
        "synthesized {rendered_count} vocal part(s) to {}",
        vocals_dir.display()
    ))
}
