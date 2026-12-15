//! `mz desk`: launch the companion UI, or run its headless
//! `--check-render` / `--check-engine` checks.

use crate::errors::usage;
use crate::render_profile;
use anyhow::Result;
use muzdesk::{DeskLaunchOptions, run_check_engine, run_desk};
use std::path::{Path, PathBuf};

/// `mz desk` arguments.
#[derive(Debug, clap::Args)]
pub(crate) struct DeskCmd {
    /// Path to a `.mz` piece file or piece directory (omit to open the current or default piece)
    path: Option<PathBuf>,
    /// Render a headless UI screenshot to this PNG file and exit (implies `--silent`)
    #[arg(long)]
    check_render: Option<PathBuf>,
    /// Select a named UI layout scene (for `--check-render` or initial view)
    #[arg(long)]
    scene: Option<String>,
    /// Run headless audio-engine self-checks and exit (implies `--silent`)
    #[arg(long)]
    check_engine: bool,
    /// Viewport size as `WxH` in pixels
    #[arg(long, default_value = "1680x980")]
    size: String,
    /// Start without opening a hardware audio output device
    #[arg(long)]
    silent: bool,
    /// Play the desk keyboard from hardware MIDI: every hardware port, or the ports
    /// whose name contains SOURCE
    #[arg(long, value_name = "SOURCE", num_args = 0..=1, default_missing_value = "")]
    midi_in: Option<String>,
    /// Skip the project daemon and use separate plugin hosts for offline renders
    #[arg(long)]
    no_daemon: bool,
}

/// `mz desk`: the companion UI, or one of its headless checks.
pub(crate) fn run(cmd: DeskCmd) -> Result<()> {
    let (w, h) = parse_viewport_size(&cmd.size)?;
    let check_engine = cmd.check_engine;
    let opts = DeskLaunchOptions {
        project_path: cmd.path.map(|p| p.to_string_lossy().into_owned()),
        check_render_out: cmd
            .check_render
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned()),
        scene: cmd.scene,
        check_engine,
        silent: cmd.silent || cmd.check_render.is_some() || check_engine,
        viewport: (w, h),
        scale: 1.0,
        midi_input: cmd
            .midi_in
            .as_deref()
            .map(muzdesk::MidiInputOptions::from_source_spec),
        daemon: !cmd.no_daemon,
    };
    let profile = std::env::var("MZ_PROFILE");
    if check_engine && matches!(profile.as_deref(), Ok("full" | "audition")) {
        let path = opts.project_path.as_deref().map(Path::new);
        let (ws, _, _) = muzdesk::engine::compile_default_or_target(path);
        let profile = muzdesk::engine::profile_workspace(ws, profile.as_deref() == Ok("audition"))?;
        render_profile::report_desk(profile)?;
    } else if check_engine {
        let rep = run_check_engine(&opts)?;
        crate::cli_output::report(format_args!(
            "desk check-engine ok: piece=`{}` frames={} master_peak={:.3} strip_peak={:.3} loop_wrap={} noodle_peak={:.3} cas_rev={} abx={} snd_fds={}",
            rep.piece_name,
            rep.frames_advanced,
            rep.master_peak,
            rep.max_strip_peak,
            rep.loop_wrapped,
            rep.paused_noodle_peak,
            rep.cas_revision_after,
            rep.abx_switched,
            rep.snd_fd_count,
        ))?;
    } else if let Some(report) = run_desk(opts)?
        && let Some(out) = &cmd.check_render
    {
        crate::cli_output::report(format_args!(
            "desk check-render ok: {}x{} scene=`{}` ({:?}, {} UI instances) -> {}",
            report.width,
            report.height,
            report.scene,
            report.backend,
            report.instance_count,
            out.display()
        ))?;
    }
    Ok(())
}

fn parse_viewport_size(spec: &str) -> Result<(u32, u32)> {
    let invalid = || {
        usage(format!(
            "invalid `--size {spec}`; expected `WxH`, e.g. `1680x980`"
        ))
    };
    let (w_str, h_str) = spec
        .split_once('x')
        .or_else(|| spec.split_once('X'))
        .ok_or_else(invalid)?;
    let w: u32 = w_str.parse().map_err(|_| invalid())?;
    let h: u32 = h_str.parse().map_err(|_| invalid())?;
    if w < 320 || h < 240 {
        return Err(usage(format!(
            "viewport `--size {spec}` is too small; minimum is 320x240"
        )));
    }
    Ok((w, h))
}
