//! `mz`: the command line. Each command's arguments and work live in its
//! `cli_*` module; this file parses the command line and dispatches.

mod check_report;
mod cli_changes;
mod cli_check;
mod cli_collab;
mod cli_daemon;
mod cli_dawproject;
#[cfg(feature = "desk")]
mod cli_desk;
mod cli_device_state;
mod cli_devices;
mod cli_diag;
mod cli_docs;
mod cli_eval;
mod cli_fmt;
mod cli_import;
mod cli_kernels;
mod cli_output;
mod cli_render;
mod cli_stems;
mod cli_tokens;
mod cli_vocals;
mod errors;
mod eval_json;
mod render_profile;
mod resources;

use anyhow::Result;
use clap::{Parser, Subcommand};
pub use cli_diag::render_diagnostics;
use errors::Exit;
use muz_score::{CompiledWorkspace, compile_target};
use std::path::Path;
use std::process::ExitCode;

#[derive(Debug, Parser)]
#[command(
    name = "mz",
    version,
    about = "muz2 musical score, synthesis, and studio toolchain"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Check a piece or part. Add `--audio` for rendered rules and master measurements
    Check(cli_check::CheckCmd),
    /// Inspect a compiled `.mz` piece or evaluate an expression in it
    Eval(cli_eval::EvalCmd),
    /// Read source from stdin and emit syntax kinds and UTF-8 byte spans as JSON
    Tokens,
    /// Format `.mz` source files canonically
    Fmt(cli_fmt::FmtCmd),
    /// Render a `.mz` piece, part, or section to audio
    Render(cli_render::RenderCmd),
    /// Export track and bus stems to WAV and/or WavPack
    Stems(cli_stems::StemsCmd),
    /// Export DAWProject or MIDI (`--strict` checks only content within the chosen format)
    Dawproject(cli_dawproject::DawprojectCmd),
    /// Import a file into a piece
    Import {
        #[command(subcommand)]
        what: cli_import::ImportCommand,
    },
    /// Synthesize vocal parts through the configured vocal backend
    Vocals(cli_vocals::VocalsCmd),
    /// List built-in devices, inspect device and plugin parameters, or write a plugin's state
    Devices {
        #[command(subcommand)]
        action: cli_devices::DevicesCommand,
    },
    /// Inspect, stop, or restart the running `mz-daemon`
    Daemon {
        #[command(subcommand)]
        action: cli_daemon::DaemonCommand,
    },
    #[cfg(feature = "desk")]
    /// Launch the `mz desk` companion UI (or run headless `--check-render` / `--check-engine` checks)
    Desk(cli_desk::DeskCmd),
    /// Inspect or record `.muzdesk/notes/` entries
    Note(cli_collab::NoteCmd),
    /// Inspect, create, or answer `.muzdesk/requests/` A/B listening checkpoints
    Request(cli_collab::RequestCmd),
    /// Stage a `.muzdesk/changes/<ulid>.toml` parameter override against the current `.mz` tree
    Stage(cli_collab::StageCmd),
    /// Write a staged parameter or score edit to its `.mz` source
    Apply(cli_collab::ApplyCmd),
    /// List, rebase, or discard staged `.muzdesk/changes/` records
    Changes {
        #[command(subcommand)]
        action: cli_changes::ChangesCommand,
    },
    /// Read bundled `mz` language and stdlib documentation topics
    Docs {
        /// Documentation topic to print (omit for the index and topic list)
        topic: Option<String>,
    },
    /// Host one external plugin for an offline render over stdin/stdout (`mz` starts this
    /// itself, so a crashing plugin cannot take the render down)
    #[command(hide = true)]
    PluginHost,
    #[cfg(feature = "desk")]
    #[command(hide = true)]
    LiveEngine,
}

/// Runs the command. A failure is printed as `Error: ...` with its causes,
/// and the exit status says what kind of failure it was ([`Exit`]).
fn main() -> ExitCode {
    match run(Cli::parse().command) {
        Ok(()) => Exit::Success.into(),
        Err(error) => {
            eprintln!("Error: {error:?}");
            errors::exit_of(&error).into()
        }
    }
}

fn run(command: Command) -> Result<()> {
    match command {
        Command::Check(cmd) => cli_check::run(cmd),
        Command::Eval(cmd) => cli_eval::run(cmd),
        Command::Tokens => cli_tokens::run(),
        Command::Fmt(cmd) => cli_fmt::run(cmd),
        Command::Render(cmd) => cli_render::run(cmd),
        Command::Stems(cmd) => cli_stems::run(cmd),
        Command::Dawproject(cmd) => cli_dawproject::run(cmd),
        Command::Import { what } => print(cli_import::run_import(&what)),
        Command::Vocals(cmd) => cli_vocals::run(cmd),
        Command::Devices { action } => cli_devices::run(action),
        Command::Daemon { action } => print(cli_daemon::run(action)),
        #[cfg(feature = "desk")]
        Command::Desk(cmd) => cli_desk::run(cmd),
        Command::Note(cmd) => cli_collab::run_note_cmd(cmd),
        Command::Request(cmd) => cli_collab::run_request_cmd(cmd),
        Command::Stage(cmd) => cli_collab::run_stage_cmd(cmd),
        Command::Apply(cmd) => cli_collab::run_apply_cmd(cmd),
        Command::Changes { action } => print(cli_changes::run(action)),
        Command::Docs { topic } => print(cli_docs::run_docs(topic.as_deref())),
        #[cfg(feature = "desk")]
        Command::LiveEngine => muzdesk::engine::serve_live_engine(),
        Command::PluginHost => {
            muz_plugins::serve_plugin_host_stdio(|host, device| host.load_device(device))?;
            Ok(())
        }
    }
}

/// Prints a command's report on stdout.
fn print(report: Result<String>) -> Result<()> {
    println!("{}", report?);
    Ok(())
}

fn compile_or_report(path: &Path) -> Result<CompiledWorkspace> {
    compile_workspace(path, true)
}

/// Compiles `path`. Errors are printed to stderr and fail; warnings are
/// printed to stderr only when `warnings_to_stderr` is set (otherwise the
/// caller reports them).
fn compile_workspace(path: &Path, warnings_to_stderr: bool) -> Result<CompiledWorkspace> {
    match compile_target(path) {
        Ok(ws) => {
            if warnings_to_stderr && !ws.warnings.is_empty() {
                eprintln!("{}", render_diagnostics(&ws.warnings));
            }
            Ok(ws)
        }
        Err(diags) => {
            let rendered = render_diagnostics(&diags);
            eprintln!("{rendered}");
            Err(errors::compile_failed(format!(
                "compilation failed with {} diagnostic(s)",
                diags.len()
            )))
        }
    }
}

#[cfg(test)]
#[allow(non_snake_case)]
mod W_render_cli_tests;

#[cfg(test)]
#[allow(non_snake_case)]
mod W_render_agreement_tests;

#[cfg(test)]
#[allow(non_snake_case)]
mod W_render_verify_cli_tests;

#[cfg(test)]
mod tests;
