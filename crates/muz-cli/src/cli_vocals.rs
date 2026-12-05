//! `mz vocals`: synthesize (or warm the caches of) every vocal part of a
//! piece through the configured vocal backend, one WAV per part.

use crate::cli_render::{emit_render_warnings, render_error};
use crate::compile_or_report;
use crate::errors::compile_failed;
use anyhow::Result;
use muz_kernels::write_wav_stereo;
use muz_perform::lower_part_performed;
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
    /// Re-synthesize all vocal phrases instead of reading the vocal cache
    #[arg(long)]
    fresh: bool,
}

/// `mz vocals`.
pub(crate) fn run(cmd: VocalsCmd) -> Result<()> {
    println!(
        "{}",
        run_vocals(&cmd.path, cmd.out_dir.as_deref(), cmd.fresh)?
    );
    Ok(())
}

pub fn run_vocals(path: &Path, out_dir: Option<&Path>, fresh: bool) -> Result<String> {
    let ws = compile_or_report(path)?;
    let vocals_dir = out_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(|| ws.root_dir.join("vocals"));
    std::fs::create_dir_all(&vocals_dir)?;

    let total_frames = vocal_piece_frames(&ws.topology, CANONICAL_VOCAL_SAMPLE_RATE);

    let dev_by_id: BTreeMap<NodeId, &DeviceInstanceSpec> =
        ws.topology.devices.iter().map(|d| (d.node_id, d)).collect();
    let dev_by_part: BTreeMap<&str, &DeviceInstanceSpec> = ws
        .topology
        .tracks
        .iter()
        .filter_map(|tr| {
            let pid = tr.part_id.as_deref()?;
            let dev = tr
                .instrument_node
                .and_then(|nid| dev_by_id.get(&nid).copied())?;
            Some((pid, dev))
        })
        .collect();

    let mut rendered_count = 0usize;
    for (part_id, part) in &ws.parts {
        let dev = dev_by_part.get(part_id.as_str()).copied();
        let is_vocal_part = matches!(
            ws.part_voice_modes.get(part_id),
            Some(VoiceMode::Vocal { .. })
        ) || ws
            .part_section_voice_modes
            .get(part_id)
            .is_some_and(|list| {
                list.iter()
                    .any(|s| matches!(s.voice_mode, VoiceMode::Vocal { .. }))
            })
            || dev.is_some_and(|d| {
                d.spec.type_id == "vocal.synth" || d.spec.category == DeviceCategory::VocalSynth
            })
            || !part.syllables.is_empty();
        if !is_vocal_part {
            continue;
        }
        let performed =
            lower_part_performed(part, ws.part_performance.get(part_id), &ws.topology.spine)
                .map_err(|e| {
                    compile_failed(format!("failed to perform vocal part `{part_id}`: {e}"))
                })?;
        let has_lyrics = performed.tones.iter().any(|t| !t.lyric.trim().is_empty())
            || !part.syllables.is_empty();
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
            Some(&ws.root_dir),
            &reqs,
            has_lyrics,
            &policy,
            CANONICAL_VOCAL_SAMPLE_RATE,
            total_frames,
        )
        .map_err(render_error)?;
        emit_render_warnings(&warnings);
        let wav_path = vocals_dir.join(format!("{part_id}.wav"));
        write_wav_stereo(&wav_path, out.sample_rate, &out.left, &out.right)?;
        rendered_count += 1;
    }

    Ok(format!(
        "synthesized {rendered_count} vocal part(s) to {}",
        vocals_dir.display()
    ))
}
