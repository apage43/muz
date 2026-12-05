//! Daemon attach for `mz apply`, `mz changes rebase`, `mz render`, `mz check --audio`, `mz stems` and
//! `mz devices inspect` (DESIGN 22).
//!
//! Each command runs through the `mz-daemon` that serves its project when one is running and
//! in this process otherwise; `--daemon` requires the daemon and `--no-daemon` forbids it.
//! Renders through the daemon run the same `muz-render` request in a supervised worker and
//! come back as the `RenderOutput` the in-process path would have produced, so everything
//! after the render (files, reports, measurements) is shared. An apply through the daemon is
//! fenced by its edit lease.

use crate::errors::{Coded, HasCode};
use crate::render_diagnostics;
use anyhow::Result;
use muz_kernels::builtin_device_specs;
use muz_plugins::PluginParamSummary;
use muz_proto::JobWarning;
use muz_render::{RenderOutput, RenderRequest, VocalPolicy};
use muz_score::CompiledWorkspace;
use muz_types::DiagCode;
use muz_workspace::{
    AttachError, AttachScope, ClientError, DaemonChoice, DaemonMode, ErrorCode, Session,
    attach::{self, DaemonRenderError},
};
use std::path::Path;

/// `--daemon` / `--no-daemon`.
#[derive(Debug, Clone, Copy, Default, clap::Args)]
pub struct DaemonFlags {
    /// Run through the running `mz-daemon`; fail when none serves this project
    #[arg(long, conflicts_with = "no_daemon")]
    pub daemon: bool,
    /// Run in this process even when a daemon is running
    #[arg(long)]
    pub no_daemon: bool,
}

impl DaemonFlags {
    pub fn choice(self) -> DaemonChoice {
        DaemonChoice::new(if self.daemon {
            DaemonMode::Require
        } else if self.no_daemon {
            DaemonMode::Forbid
        } else {
            DaemonMode::Auto
        })
    }
}

/// How this process names itself to the daemon (and so to clients its leases refuse).
fn label(command: &str) -> String {
    format!("mz {command} (pid {})", std::process::id())
}

/// Reports an attach failure with its code, keeping the typed error in the chain.
pub(crate) fn attach_error(error: AttachError) -> anyhow::Error {
    anyhow::Error::new(Coded(error))
}

impl HasCode for AttachError {
    fn code(&self) -> DiagCode {
        AttachError::code(self)
    }
}

impl HasCode for DaemonRenderError {
    fn code(&self) -> DiagCode {
        DaemonRenderError::code(self)
    }
}

/// The daemon session that renders `path` for `command`, or `None` to render in this
/// process. `MZ_PROFILE` measures this process, so profiling never attaches.
pub(crate) fn attach_render(
    choice: &DaemonChoice,
    path: &Path,
    command: &str,
) -> Result<Option<Session>> {
    if choice.mode != DaemonMode::Forbid
        && std::env::var_os("MZ_PROFILE").is_some_and(|v| !v.is_empty())
    {
        if choice.mode == DaemonMode::Require {
            return Err(attach_error(AttachError::InProcessOnly {
                what: "`MZ_PROFILE` profiling",
            }));
        }
        return Ok(None);
    }
    attach::attach(choice, AttachScope::Render(path), &label(command)).map_err(attach_error)
}

/// Prints a daemon render's warnings on stderr as diagnostics.
fn print_warnings(warnings: &[JobWarning]) {
    if !warnings.is_empty() {
        let diagnostics: Vec<_> = warnings.iter().map(JobWarning::to_diagnostic).collect();
        eprintln!("{}", render_diagnostics(&diagnostics));
    }
}

/// Runs `request` on `ws` in the daemon's worker. Warnings, and the diagnostic of a refused
/// patch program, are printed where the in-process path prints them; the returned output
/// carries no warnings of its own, and the warnings come back beside it.
pub(crate) fn render(
    session: &mut Session,
    ws: &CompiledWorkspace,
    tail_s: Option<f64>,
    vocals: VocalPolicy,
    request: &RenderRequest,
    sample_rate: u32,
) -> Result<(RenderOutput, Vec<JobWarning>), DaemonRenderError> {
    match attach::render_watched(session, ws, tail_s, vocals, request, sample_rate, &|_| true) {
        Ok(rendered) => {
            print_warnings(&rendered.warnings);
            Ok((rendered.output, rendered.warnings))
        }
        Err(error) => {
            if let DaemonRenderError::Failed(failure) = &error {
                print_warnings(&failure.warnings);
                if !failure.diagnostics.is_empty() {
                    eprintln!("{}", render_diagnostics(&failure.diagnostics));
                }
            }
            Err(error)
        }
    }
}

/// Reports a failed daemon render like an in-process render failure: its code, then its
/// message.
pub(crate) fn render_failure(error: DaemonRenderError) -> anyhow::Error {
    match error {
        DaemonRenderError::Attach(error) => attach_error(error),
        failed => anyhow::Error::new(Coded(failed)),
    }
}

/// The daemon session that edits the collaboration store at `root` for `command`, or `None`
/// to edit in this process.
pub(crate) fn attach_edit(
    choice: &DaemonChoice,
    root: &Path,
    command: &str,
) -> Result<Option<Session>> {
    attach::attach(choice, AttachScope::Edit(root), &label(command)).map_err(attach_error)
}

/// `mz apply`: through the daemon serving `root` (fenced by its edit lease), otherwise
/// in-process.
pub(crate) fn apply(choice: &DaemonChoice, root: &Path, change_ulid: &str) -> Result<String> {
    let Some(mut session) = attach_edit(choice, root, "apply")? else {
        return crate::cli_collab::run_apply(root, change_ulid);
    };
    if let Some(report) = crate::cli_changes::already_applied(root, change_ulid)? {
        return Ok(report);
    }
    let t0 = std::time::Instant::now();
    let revision = session.apply_change(change_ulid)?;
    Ok(crate::cli_collab::apply_report(change_ulid, revision, t0))
}

/// `mz devices inspect`: an external plugin is loaded in a daemon worker when a daemon runs,
/// so a crashing plugin takes down the worker instead of this process. Built-in devices are
/// described from the catalogue either way.
pub(crate) fn devices_inspect(
    choice: &DaemonChoice,
    alias_or_path: &str,
    json: bool,
) -> Result<String> {
    let builtin = builtin_device_specs()
        .iter()
        .any(|spec| spec.type_id == alias_or_path);
    // A built-in device loads nothing, so it does not look for a daemon unless `--daemon`
    // requires one.
    if builtin && choice.mode != DaemonMode::Require {
        return crate::cli_devices::run_devices_inspect(alias_or_path, json);
    }
    let session = attach::attach(choice, AttachScope::Any, &label("devices inspect"))
        .map_err(attach_error)?;
    let Some(mut session) = session.filter(|_| !builtin) else {
        return crate::cli_devices::run_devices_inspect(alias_or_path, json);
    };
    match attach::inspect_plugin(&mut session, alias_or_path) {
        Ok(inspection) => {
            let params: Vec<PluginParamSummary> = inspection
                .params
                .into_iter()
                .map(|p| PluginParamSummary {
                    id: p.id,
                    name: p.name,
                    module: p.module,
                    min: p.min,
                    max: p.max,
                    default: p.default,
                    is_stepped: p.is_stepped,
                })
                .collect();
            crate::cli_devices::format_plugin_inspection(
                alias_or_path,
                &inspection.path,
                &inspection.format,
                inspection.plugin_id.as_deref(),
                &params,
                json,
            )
        }
        Err(AttachError::Client(ClientError::Daemon {
            code: ErrorCode::PluginResolve,
            message,
        })) => Err(anyhow::anyhow!(
            "unknown built-in device or external plugin `{alias_or_path}`: {message}"
        )),
        Err(AttachError::Client(ClientError::Daemon {
            code: ErrorCode::PluginInspect,
            message,
        })) => Err(anyhow::anyhow!(
            "failed inspecting external plugin `{alias_or_path}`: {message}"
        )),
        Err(error) => Err(attach_error(error)),
    }
}
