use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use muz_score::{CompiledWorkspace, ScoreEvent, compile_target};
use muz_syntax::format_source;
use muz_types::{Diagnostic, DiagnosticSeverity};
use std::path::{Path, PathBuf};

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
    /// Typecheck, unit-check, and verify prosody/assets on a `.mz` piece or single part
    Check { path: PathBuf },
    /// Evaluate `.mz` expressions or inspect resolved score/performance structures
    Eval {
        path: PathBuf,
        #[arg(long)]
        json: bool,
    },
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
        Command::Check { path } => {
            let summary = run_check(&path)?;
            println!("{summary}");
        }
        Command::Eval { path, json } => {
            let out = run_eval(&path, json)?;
            println!("{out}");
        }
        Command::Fmt { check, paths } => {
            let targets = if paths.is_empty() {
                vec![PathBuf::from(".")]
            } else {
                paths
            };
            let report = run_fmt(&targets, check)?;
            if !report.is_empty() {
                println!("{report}");
            }
        }
        Command::Render {
            path,
            out,
            section,
            fresh: _,
            preview: _,
        } => {
            // Compile workspace via spine-first loader; ready for Stream 1B engine wiring at Wave 1 merge.
            let ws = compile_or_report(&path)?;
            let out_path = out.unwrap_or_else(|| PathBuf::from(format!("{}.wav", ws.topology.piece_name)));
            bail!(
                "compiled `{}` ({} parts, {} tracks) targeting `{}` (section: {:?}); audio render backend plugs in with Stream 1B merge",
                ws.topology.piece_name,
                ws.parts.len(),
                ws.topology.tracks.len(),
                out_path.display(),
                section
            );
        }
        Command::Docs { topic } => {
            println!("mz docs ({})", topic.as_deref().unwrap_or("index"));
        }
        other => {
            bail!("subcommand not yet wired in wave 1A front-end: {other:?}");
        }
    }
    Ok(())
}

pub fn run_check(path: &Path) -> Result<String> {
    let ws = compile_or_report(path)?;
    let total_voicings: usize = ws.parts.values().map(|p| p.events.len()).sum();
    Ok(format!(
        "ok: {} ({} file{}, {} sections, {} parts, {} voicings, {} patches, {} tracks, {} gates)",
        ws.topology.piece_name,
        ws.loaded_files.len(),
        if ws.loaded_files.len() == 1 { "" } else { "s" },
        ws.topology.spine.sections.len(),
        ws.parts.len(),
        total_voicings,
        ws.patches.len(),
        ws.topology.tracks.len(),
        ws.topology.gates.len(),
    ))
}

pub fn run_eval(path: &Path, json: bool) -> Result<String> {
    let ws = compile_or_report(path)?;
    if json {
        let payload = serde_json::json!({
            "piece": ws.topology.piece_name,
            "loaded_files": ws.loaded_files,
            "topology": ws.topology,
            "parts": ws.parts,
        });
        return Ok(serde_json::to_string_pretty(&payload)?);
    }

    let mut out = String::new();
    let total_end = ws
        .topology
        .spine
        .sections
        .last()
        .map_or(muz_types::ScoreTick::ZERO, |s| s.span.end);
    let total_s = ws.topology.spine.ticks_to_seconds(total_end).0;
    out.push_str(&format!(
        "piece: {} ({:.2}s total)\n",
        ws.topology.piece_name, total_s
    ));
    if let Some(key) = ws.topology.spine.key {
        out.push_str(&format!("key: {:?} {:?}\n", key.root, key.mode));
    }
    out.push_str("sections:\n");
    for sec in &ws.topology.spine.sections {
        let s0 = ws.topology.spine.ticks_to_seconds(sec.span.start).0;
        let s1 = ws.topology.spine.ticks_to_seconds(sec.span.end).0;
        out.push_str(&format!(
            "  - {:<12} {}/{}  {:.2}s..{:.2}s  ({} chords)\n",
            sec.id,
            sec.meter.beats,
            sec.meter.unit,
            s0,
            s1,
            sec.harmony.len()
        ));
    }
    if !ws.parts.is_empty() {
        out.push_str("parts:\n");
        for (id, part) in &ws.parts {
            let tone_count: usize = part
                .events
                .iter()
                .map(|ev| match ev {
                    ScoreEvent::Voicing { tones, .. } => tones.len(),
                })
                .sum();
            out.push_str(&format!(
                "  - {:<14} {} voicings, {} tones, {} syllables\n",
                id,
                part.events.len(),
                tone_count,
                part.syllables.len()
            ));
        }
    }
    if !ws.patches.is_empty() {
        out.push_str("patches:\n");
        for (name, cp) in &ws.patches {
            out.push_str(&format!(
                "  - {:<14} {} ops, {} state slots, {} delay slots\n",
                name,
                cp.program.ops.len(),
                cp.program.state_f32_slots,
                cp.program.delay_line_slots
            ));
        }
    }
    if !ws.topology.tracks.is_empty() {
        out.push_str("tracks:\n");
        for tr in &ws.topology.tracks {
            out.push_str(&format!(
                "  - {:<14} -> {} @ {:+.1}dB ({} inserts)\n",
                tr.track_id,
                tr.output_bus,
                tr.send_gain_db,
                tr.insert_nodes.len()
            ));
        }
    }
    Ok(out.trim_end().to_owned())
}

pub fn run_fmt(paths: &[PathBuf], check: bool) -> Result<String> {
    let mut mz_files = Vec::new();
    for p in paths {
        collect_mz_files(p, &mut mz_files)?;
    }
    mz_files.sort();
    mz_files.dedup();

    let mut unformatted = Vec::new();
    let mut changed = 0usize;

    for file in &mz_files {
        let src = std::fs::read_to_string(file)?;
        let path_str = file.to_string_lossy().to_string();
        let formatted = match format_source(&path_str, &src) {
            Ok(f) => f,
            Err(diags) => {
                let rendered = render_diagnostics(&diags);
                eprintln!("{rendered}");
                bail!("formatting failed with {} error(s)", diags.len());
            }
        };
        if formatted != src {
            if check {
                unformatted.push(file.display().to_string());
            } else {
                std::fs::write(file, formatted)?;
                changed += 1;
            }
        }
    }

    if check {
        if !unformatted.is_empty() {
            bail!(
                "unformatted `.mz` file(s):\n  {}",
                unformatted.join("\n  ")
            );
        }
        return Ok(format!("ok: {} `.mz` file(s) canonically formatted", mz_files.len()));
    }

    Ok(format!(
        "formatted {} of {} `.mz` file(s)",
        changed,
        mz_files.len()
    ))
}

fn collect_mz_files(path: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    if path.is_file() {
        out.push(path.to_path_buf());
        return Ok(());
    }
    if path.is_dir() {
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            let p = entry.path();
            if p.is_dir() {
                let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                if !name.starts_with('.') && name != "target" {
                    collect_mz_files(&p, out)?;
                }
            } else if p.extension().is_some_and(|e| e == "mz") {
                out.push(p);
            }
        }
        return Ok(());
    }
    bail!("path does not exist: {}", path.display());
}

fn compile_or_report(path: &Path) -> Result<CompiledWorkspace> {
    match compile_target(path) {
        Ok(ws) => Ok(ws),
        Err(diags) => {
            let rendered = render_diagnostics(&diags);
            eprintln!("{rendered}");
            bail!("compilation failed with {} diagnostic(s)", diags.len());
        }
    }
}

pub fn render_diagnostics(diags: &[Diagnostic]) -> String {
    let mut out = String::new();
    for d in diags {
        let level = match d.severity {
            DiagnosticSeverity::Error => "error",
            DiagnosticSeverity::Warning => "warning",
            DiagnosticSeverity::Note => "note",
        };
        let (line, col, snippet) = source_location(&d.file, d.span.start as usize);
        out.push_str(&format!("{level}[{}]: {}\n", d.code, d.message));
        out.push_str(&format!("  --> {}:{}:{}\n", d.file, line, col));
        if let Some(line_text) = snippet {
            out.push_str(&format!("   |\n{line:>2} | {line_text}\n   |\n"));
        }
    }
    out.trim_end().to_owned()
}

fn source_location(file: &str, byte_offset: usize) -> (usize, usize, Option<String>) {
    let Ok(src) = std::fs::read_to_string(file) else {
        return (1, 1, None);
    };
    let clamped = byte_offset.min(src.len());
    let prefix = &src[..clamped];
    let line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
    let line_start = prefix.rfind('\n').map_or(0, |idx| idx + 1);
    let col = clamped.saturating_sub(line_start) + 1;
    let line_end = src[line_start..]
        .find('\n')
        .map_or(src.len(), |rel| line_start + rel);
    Some(src[line_start..line_end].to_owned())
        .map(|s| (line, col, Some(s)))
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_check_eval_and_fmt_roundtrip_with_isolated_part() {
        let dir = tempfile::tempdir().unwrap();
        let spine = dir.path().join("spine.mz");
        let bass = dir.path().join("bass.mz");
        let broken = dir.path().join("broken.mz");

        std::fs::write(
            &spine,
            "piece cli_demo\nmeter 4/4\ntempo 120bpm\nkey E minor\nform verse:4\nharmony verse = | Em7 | Cmaj7 | G | D/F# |\n",
        )
        .unwrap();
        std::fs::write(
            &bass,
            "// Bass part comment\npart   bass  in  verse :  Mono {\n  score {\n    | e2:w | c2:w | g2:w | f#2:w |\n  }\n}\ntrack bass_trk = bass -> synth.studio(cutoff = 800Hz) -> master @ -3.0dB\n",
        )
        .unwrap();
        std::fs::write(&broken, "let fail = drum_grid(\"x...\")\n").unwrap();

        // Isolated `mz check bass.mz` succeeds right beside broken sibling!
        let check_msg = run_check(&bass).unwrap();
        assert!(check_msg.starts_with("ok: cli_demo"));

        // `mz eval bass.mz` works in both text and JSON modes
        let eval_txt = run_eval(&bass, false).unwrap();
        assert!(eval_txt.contains("piece: cli_demo"));
        assert!(eval_txt.contains("bass"));
        let eval_json = run_eval(&bass, true).unwrap();
        assert!(eval_json.contains("\"piece\": \"cli_demo\""));

        // `mz fmt --check` detects messy bass.mz, `mz fmt` normalizes it preserving comment, then `--check` passes!
        assert!(run_fmt(&[bass.clone()], true).is_err());
        run_fmt(&[bass.clone()], false).unwrap();
        let formatted_bass = std::fs::read_to_string(&bass).unwrap();
        assert!(formatted_bass.contains("// Bass part comment"));
        run_fmt(&[bass.clone()], true).unwrap();
    }
}
