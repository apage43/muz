use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(name = "mz", version, about = "muz2 musical score, synthesis, and studio toolchain")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Typecheck, unit-check, and verify prosody/assets on a `.mz` piece or single part
    Check { path: PathBuf },
    /// Evaluate `.mz` expressions or inspect resolved score/performance structures
    Eval { path: PathBuf },
    /// Format `.mz` source files canonically via the lossless CST
    Fmt {
        #[arg(long)]
        check: bool,
        paths: Vec<PathBuf>,
    },
    /// Render `.mz` piece, part, or section to audio
    Render {
        path: PathBuf,
        #[arg(short, long)]
        out: Option<PathBuf>,
        #[arg(long)]
        section: Option<String>,
        #[arg(long)]
        fresh: bool,
        #[arg(long)]
        preview: bool,
    },
    /// Export or warm bounded WavPack stems
    Stems { path: PathBuf },
    /// Run static and acoustic verification gates with optional baseline delta comparison
    Gate {
        path: PathBuf,
        #[arg(long)]
        section: Option<String>,
    },
    /// Export full-fidelity DAWProject bundle
    Dawproject {
        path: PathBuf,
        #[arg(short, long)]
        out: PathBuf,
        #[arg(long)]
        strict: bool,
    },
    /// Synthesize or warm cached vocal renders via configured JSON-stdio backend
    Vocals { path: PathBuf },
    /// Launch `mz desk` companion UI (or run headless `--check-render` verification)
    Desk {
        path: Option<PathBuf>,
        #[arg(long)]
        check_render: Option<PathBuf>,
        #[arg(long)]
        silent: bool,
    },
    /// Inspect or record `.muzdesk/notes/` entries
    Note { path: Option<PathBuf> },
    /// Inspect or create `.muzdesk/requests/` A/B listening checkpoints
    Request { path: Option<PathBuf> },
    /// Apply a staged `.muzdesk/changes/<ulid>.toml` override cleanly via CAS guard
    Apply { change_ulid: String },
    /// Read bundled `mz` language and stdlib documentation topics
    Docs { topic: Option<String> },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Docs { topic } => {
            println!("mz docs ({})", topic.as_deref().unwrap_or("index"));
        }
        other => {
            anyhow::bail!("subcommand not yet wired in milestone 0 skeleton: {other:?}");
        }
    }
    Ok(())
}
