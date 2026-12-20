//! `mz devices list|inspect|state`: the built-in device catalogue and the
//! parameters of external plugins.

use crate::{cli_daemon, cli_device_state};
use anyhow::Result;
use muz_kernels::builtin_device_specs;
use muz_plugins::{inspect_plugin_params, resolve_plugin};
use muz_types::ParamScale;
use std::io::Write;
use std::path::PathBuf;

#[derive(Debug, clap::Subcommand)]
pub(crate) enum DevicesCommand {
    /// List all built-in devices with categories and parameter names
    List {
        /// Print the built-in device list as JSON
        #[arg(long)]
        json: bool,
    },
    /// Inspect a built-in device id or an external CLAP/VST3 plugin alias or path
    Inspect {
        /// Built-in device id (e.g. `eq.param`) or external plugin alias or path
        alias_or_path: String,
        /// Print device or plugin parameters as JSON
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        daemon: cli_daemon::DaemonFlags,
    },
    /// Write the state an external CLAP/VST3 plugin saves (for a project `state = "..."` file)
    State {
        /// External CLAP/VST3 plugin alias or path
        alias_or_path: String,
        /// Override the plugin id (CLAP) or class id (VST3) inside the module
        #[arg(long = "class")]
        class: Option<String>,
        /// Load this state file into the plugin first, so the plugin checks and re-saves it
        #[arg(long)]
        load: Option<PathBuf>,
        /// Write the plugin state to this file
        #[arg(short, long)]
        out: PathBuf,
    },
}

/// `mz devices list|inspect|state`.
pub(crate) fn run(action: DevicesCommand) -> Result<()> {
    let report = match action {
        DevicesCommand::List { json } => run_devices_list(json)?,
        DevicesCommand::Inspect {
            alias_or_path,
            json,
            daemon,
        } => {
            let output = json
                .then(muz_plugins::isolation::reserve_stdout)
                .transpose()?;
            let report = cli_daemon::devices_inspect(&daemon.choice(), &alias_or_path, json)?;
            if let Some(mut output) = output {
                return crate::cli_output::output_result(writeln!(output, "{report}"));
            }
            report
        }
        DevicesCommand::State {
            alias_or_path,
            class,
            load,
            out,
        } => cli_device_state::run(&alias_or_path, class.as_deref(), load.as_deref(), &out)?,
    };
    crate::cli_output::report(report)
}

pub fn run_devices_list(json: bool) -> Result<String> {
    let specs = builtin_device_specs();
    if json {
        return Ok(serde_json::to_string_pretty(&specs)?);
    }
    let mut out = format!("built-in devices ({}):\n", specs.len());
    out.push_str("| Device | Category | I/O | Params |\n");
    out.push_str("| --- | --- | --- | --- |\n");
    for spec in &specs {
        let io_str = if spec.sidechain_in_channels > 0 {
            format!(
                "{}/{}+sc{}",
                spec.audio_in_channels, spec.audio_out_channels, spec.sidechain_in_channels
            )
        } else {
            format!("{}/{}", spec.audio_in_channels, spec.audio_out_channels)
        };
        let params_str = if spec.params.is_empty() {
            "-".to_owned()
        } else {
            spec.params
                .iter()
                .map(|p| p.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        out.push_str(&format!(
            "| {} | {:?} | {} | {} |\n",
            spec.type_id, spec.category, io_str, params_str
        ));
    }
    Ok(out.trim_end().to_owned())
}

fn format_param_scale(scale: ParamScale) -> String {
    match scale {
        ParamScale::Linear { min, max } => format!("linear({min}..{max})"),
        ParamScale::LogHz { min_hz, max_hz } => format!("log_hz({min_hz}..{max_hz}Hz)"),
        ParamScale::Decibel { min_db, max_db } => format!("dB({min_db}..{max_db})"),
        ParamScale::Stepped { steps } => format!("stepped({steps})"),
        ParamScale::Boolean => "bool".to_owned(),
    }
}

pub fn run_devices_inspect(alias_or_path: &str, json: bool) -> Result<String> {
    let specs = builtin_device_specs();
    if let Some(spec) = specs.into_iter().find(|s| s.type_id == alias_or_path) {
        if json {
            let payload = serde_json::json!({
                "kind": "builtin",
                "type_id": spec.type_id,
                "category": spec.category,
                "audio_in_channels": spec.audio_in_channels,
                "audio_out_channels": spec.audio_out_channels,
                "sidechain_in_channels": spec.sidechain_in_channels,
                "supports_exact_checkpoint": spec.supports_exact_checkpoint,
                "params": spec.params,
            });
            return Ok(serde_json::to_string_pretty(&payload)?);
        }
        let mut out = format!(
            "device: {} (builtin, {:?}, in={}, out={}, sidechain={}, checkpoint={})\n",
            spec.type_id,
            spec.category,
            spec.audio_in_channels,
            spec.audio_out_channels,
            spec.sidechain_in_channels,
            spec.supports_exact_checkpoint
        );
        if spec.params.is_empty() {
            out.push_str("params: (none)");
            return Ok(out);
        }
        out.push_str("| Idx | ID | Label | Default | Scale | Auto | Per-Voice |\n");
        out.push_str("| --- | --- | --- | --- | --- | --- | --- |\n");
        for p in &spec.params {
            out.push_str(&format!(
                "| {} | {} | {} | {:.4} | {} | {} | {} |\n",
                p.index.0,
                p.id,
                p.label,
                p.default_value,
                format_param_scale(p.scale),
                p.automatable,
                p.per_voice
            ));
        }
        return Ok(out.trim_end().to_owned());
    }

    let resolved = resolve_plugin(alias_or_path).map_err(|e| {
        anyhow::anyhow!("unknown built-in device or external plugin `{alias_or_path}`: {e}")
    })?;
    let params = inspect_plugin_params(alias_or_path)
        .map_err(|e| anyhow::anyhow!("failed inspecting external plugin `{alias_or_path}`: {e}"))?;
    format_plugin_inspection(
        alias_or_path,
        &resolved.path.display().to_string(),
        &format!("{:?}", resolved.format),
        resolved.plugin_id.as_deref(),
        &params,
        json,
    )
}

/// The `mz devices inspect` report of an external plugin, inspected in-process or by a
/// daemon worker. `format` is `Clap` or `Vst3`.
pub(crate) fn format_plugin_inspection(
    alias_or_path: &str,
    path: &str,
    format: &str,
    plugin_id: Option<&str>,
    params: &[muz_plugins::PluginParamSummary],
    json: bool,
) -> Result<String> {
    if json {
        let param_rows: Vec<serde_json::Value> = params
            .iter()
            .map(|p| {
                serde_json::json!({
                    "key": format!("p{}", p.id),
                    "id": p.id,
                    "name": p.name,
                    "module": p.module,
                    "min": p.min,
                    "max": p.max,
                    "default": p.default,
                    "is_stepped": p.is_stepped,
                })
            })
            .collect();
        let payload = serde_json::json!({
            "kind": "external_plugin",
            "reference": alias_or_path,
            "path": path,
            "format": format,
            "plugin_id": plugin_id,
            "params": param_rows,
        });
        return Ok(serde_json::to_string_pretty(&payload)?);
    }

    let mut out = format!(
        "plugin: {} ({}, {}, {} param(s))\n",
        alias_or_path,
        format,
        path,
        params.len()
    );
    if params.is_empty() {
        out.push_str("params: (none)");
        return Ok(out);
    }
    out.push_str("| Key | ID | Name | Module | Min | Max | Default | Stepped |\n");
    out.push_str("| --- | --- | --- | --- | --- | --- | --- | --- |\n");
    for p in params {
        out.push_str(&format!(
            "| p{} | {} | {} | {} | {:.4} | {:.4} | {:.4} | {} |\n",
            p.id,
            p.id,
            p.name,
            if p.module.is_empty() { "-" } else { &p.module },
            p.min,
            p.max,
            p.default,
            p.is_stepped
        ));
    }
    Ok(out.trim_end().to_owned())
}
