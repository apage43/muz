//! `mz import midi <file.mid> --part <name>`: one track of a Standard MIDI
//! File written as a part file for a piece (`muz_interchange::import_part`).
//! The part source goes to stdout, or to `--out`; what the part does not
//! carry from the file is listed on stderr.

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use muz_interchange::{
    PartImportError, PartImportIssue, PartImportOptions, SmfReadIssue, import_part, read_smf_file,
};
use muz_types::{CANONICAL_PPQ, ScoreTick};
use std::{io::Write, path::PathBuf};

#[derive(Debug, Subcommand)]
pub(crate) enum ImportCommand {
    /// Write one track of a Standard MIDI File as a part of a piece
    Midi(MidiImportArgs),
}

#[derive(Debug, Args)]
pub(crate) struct MidiImportArgs {
    /// Path to the `.mid` file to read
    file: PathBuf,
    /// Name of the part to write
    #[arg(long)]
    part: String,
    /// Path to the target `.mz` piece file or piece directory
    #[arg(long, default_value = ".")]
    piece: PathBuf,
    /// Track chunk to read, counted from 0 (default: the only track with notes)
    #[arg(long)]
    track: Option<usize>,
    /// MIDI channel to read, 1 to 16 (default: the only channel with notes)
    #[arg(long, value_parser = clap::value_parser!(u8).range(1..=16))]
    channel: Option<u8>,
    /// Infer named durations and a gate. Limit each onset and release error in ticks (960000 per beat)
    #[arg(long, value_name = "TICKS")]
    readable: Option<u64>,
    /// Write the part file here instead of printing it
    #[arg(short, long)]
    out: Option<PathBuf>,
}

pub(crate) fn run_import(command: &ImportCommand) -> Result<String> {
    match command {
        ImportCommand::Midi(args) => run_import_midi(args),
    }
}

fn beats(at: ScoreTick) -> String {
    let beats = at.0 as f64 / CANONICAL_PPQ as f64;
    format!("{beats}beats")
}

fn read_issue_line(issue: &SmfReadIssue) -> String {
    match *issue {
        SmfReadIssue::InexactTicks {
            track,
            first,
            count,
        } => format!(
            "{count} position(s) in track {track} fall between canonical ticks and were rounded (the first at file tick {first})"
        ),
        SmfReadIssue::UnterminatedNote {
            track,
            channel,
            key,
            start,
        } => format!(
            "the note MIDI {key} (channel {}) of track {track} at {} has no note-off; it ends with the track",
            u16::from(channel) + 1,
            beats(start)
        ),
        SmfReadIssue::OrphanNoteOff {
            track,
            channel,
            key,
            at,
        } => format!(
            "a note-off for MIDI {key} (channel {}) of track {track} at {} ends no note and is ignored",
            u16::from(channel) + 1,
            beats(at)
        ),
        SmfReadIssue::OverlappingSameKey {
            track,
            channel,
            key,
            at,
        } => format!(
            "MIDI {key} (channel {}) of track {track} starts again at {} while it still sounds",
            u16::from(channel) + 1,
            beats(at)
        ),
    }
}

fn issue_line(issue: &PartImportIssue) -> String {
    match issue {
        PartImportIssue::Read(read) => read_issue_line(read),
        PartImportIssue::CutAtSectionEnd { section, count } => {
            format!("{count} note(s) held past the end of `{section}` stop there")
        }
        PartImportIssue::ZeroLength { count } => {
            format!("{count} note(s) with no length are left out")
        }
        PartImportIssue::VelocityRounded { count, largest } => format!(
            "{count} velocity value(s) rounded to whole percent (by up to {:.2}%)",
            largest * 100.0
        ),
        PartImportIssue::Controllers { count } => {
            format!("{count} controller event(s) are not imported")
        }
        PartImportIssue::PitchBends { count } => {
            format!("{count} pitch-bend event(s) are not imported")
        }
        PartImportIssue::Tempo { at, file_bpm } => format!(
            "the file's tempo at {} ({file_bpm}bpm) differs from the piece's; the piece's tempo plays the notes",
            beats(*at)
        ),
        PartImportIssue::Meter { at, beats: n, unit } => format!(
            "the file's meter at {} ({n}/{unit}) differs from the piece's; the notes follow the piece's bars",
            beats(*at)
        ),
    }
}

fn error_text(error: &PartImportError) -> String {
    match error {
        PartImportError::InvalidPartName { name } => format!("`{name}` is not a valid part name"),
        PartImportError::PartExists { name } => {
            format!("the piece already declares part `{name}`")
        }
        PartImportError::TrackNotFound { track, tracks } => {
            format!("the file has no track {track} (it has {tracks})")
        }
        PartImportError::EmptyTrack { track } => format!("track {track} holds no notes"),
        PartImportError::NoNotes => "the file holds no notes".to_owned(),
        PartImportError::SeveralTracks { tracks } => format!(
            "several tracks hold notes ({}); choose one with `--track`",
            tracks
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        PartImportError::SeveralChannels { track, channels } => format!(
            "track {track} holds notes on several channels ({}); choose one with `--channel`",
            channels
                .iter()
                .map(|c| (u16::from(*c) + 1).to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ),
        PartImportError::EmptyChannel { track, channel } => format!(
            "track {track} holds no notes on channel {}",
            u16::from(*channel) + 1
        ),
        PartImportError::OutsideForm { at, key, form_end } => format!(
            "a note (MIDI {key}) starts at {}, outside the piece's form (which ends at {})",
            beats(*at),
            beats(*form_end)
        ),
        PartImportError::Write { section, error } => {
            format!("cannot write the notes of `{section}`: {error}")
        }
        PartImportError::Reconstruction { .. } => {
            format!("{error}. Omit `--readable` to keep performed lengths.")
        }
        PartImportError::Compile { diagnostics } => format!(
            "the written part does not compile with the piece:\n{}",
            crate::render_diagnostics(diagnostics)
        ),
    }
}

fn run_import_midi(args: &MidiImportArgs) -> Result<String> {
    let smf = read_smf_file(&args.file)
        .with_context(|| format!("cannot read `{}`", args.file.display()))?;
    let ws = crate::compile_or_report(&args.piece)?;
    let options = PartImportOptions {
        part: &args.part,
        track: args.track,
        channel: args.channel.map(|c| c - 1),
    };
    let imported = match args.readable {
        Some(limit) => muz_interchange::import_readable_part(&smf, &ws, &options, limit),
        None => import_part(&smf, &ws, &options),
    };
    let imported = match imported {
        Ok(imported) => imported,
        Err(error) => bail!("{}", error_text(&error)),
    };
    for issue in &imported.issues {
        eprintln!("note: {}", issue_line(issue));
    }
    for n in &imported.timing {
        eprintln!(
            "MIDI {} at tick {}   gate {}%   onset {:+} ticks   release {:+} ticks",
            n.key, n.start.0, n.gate_percent, n.onset_error, n.release_error
        );
    }
    let Some(out) = &args.out else {
        return Ok(imported.source);
    };
    let mut file = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(out)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            bail!("output file `{}` already exists", out.display())
        }
        Err(e) => return Err(e).with_context(|| format!("cannot write `{}`", out.display())),
    };
    file.write_all(imported.source.as_bytes())
        .with_context(|| format!("cannot write `{}`", out.display()))?;
    Ok(format!(
        "wrote part `{}` ({} notes from track {}) to {}",
        args.part,
        imported.notes,
        imported.track,
        out.display()
    ))
}
