//! Apply time on a large synthetic piece (D-store-lens A8). A parameter edit of one track in a
//! spine-first piece resolves and validates against the spine and the track's file, not by
//! compiling the whole piece twice; edits that can be observed elsewhere still see the whole
//! piece.

use crate::store::StoreError;
use crate::{CollaborationStore, compute_mz_tree_digest, generate_ulid};
use anyhow::Result;
use muz_proto::*;
use muz_score::LensEditError;
use muz_types::{LensError, ParamIdx};
use std::fmt::Write as _;
use std::time::{Duration, Instant};
use std::{fs, path::Path};
use tempfile::tempdir;

/// One part per section (eight eighth notes a bar, with a modifier) and one track with a device
/// chain feeding `band_bus`.
fn part_file(t: usize, sections: usize) -> Result<String> {
    let pitches = ["c4", "d4", "e4", "g4", "a4", "c5", "e5", "g4"];
    let mut src = String::new();
    for s in 0..sections {
        write!(src, "part p{t} in s{s} : Poly {{\n  score {{\n    ")?;
        for bar in 0..8 {
            src.push_str("| ");
            for n in 0..8 {
                src.push_str(pitches[(t + bar + n) % pitches.len()]);
                src.push_str(":e ");
            }
        }
        src.push_str("|\n  }\n  with humanize(time = 4ms, vel = 5%)\n}\n\n");
    }
    writeln!(
        src,
        "track t{t} = p{t} -> synth.studio(cutoff = {}Hz) -> [eq(), comp(ratio = 2)] -> band_bus @ -6dB",
        900 + t
    )?;
    Ok(src)
}

fn header(sections: usize) -> Result<String> {
    let mut spine = String::from("piece big\nmeter 4/4\ntempo 120bpm\nform");
    for s in 0..sections {
        write!(spine, " s{s}:8")?;
    }
    spine.push_str("\nbus band_bus = [comp(ratio = 2)] -> master @ -1dB\n");
    Ok(spine)
}

/// A spine with `sections` sections of 8 bars and `tracks` part files.
fn write_spine_piece(root: &Path, tracks: usize, sections: usize) -> Result<()> {
    fs::write(root.join("spine.mz"), header(sections)?)?;
    for t in 0..tracks {
        fs::write(root.join(format!("part{t}.mz")), part_file(t, sections)?)?;
    }
    Ok(())
}

/// The same piece in one file.
fn write_single_file_piece(root: &Path, tracks: usize, sections: usize) -> Result<()> {
    let mut src = header(sections)?;
    for t in 0..tracks {
        src.push_str(&part_file(t, sections)?);
    }
    fs::write(root.join("piece.mz"), src)?;
    Ok(())
}

fn fader(
    store: &CollaborationStore,
    root: &Path,
    target: &str,
    node: &str,
    from: f32,
    to: f32,
) -> Result<ChangeRecord> {
    let mut record = ChangeRecord::new(
        generate_ulid(),
        store.revision()?,
        compute_mz_tree_digest(root)?,
        "test",
        vec![ChangeMutation::Param(ParamOverrideOp {
            scope: None,
            node_path: node.into(),
            param: ParamIdx(0),
            param_id: "gain_db".into(),
            from_value: from,
            to_value: to,
        })],
    );
    // What the desk records: `.` for a piece opened as a directory, else the file.
    record.target_file = Some(target.into());
    Ok(record)
}

/// Apply three successive fader moves on `node` (from `start` dB down by 0.5 dB each) and return
/// the time of each apply.
fn time_applies(
    root: &Path,
    target: &str,
    node: &str,
    start: f32,
    acknowledge: bool,
) -> Result<Vec<Duration>> {
    let store = CollaborationStore::open(root)?;
    let mut times = Vec::new();
    let mut level = start;
    for _ in 0..3 {
        let mut change = fader(&store, root, target, node, level, level - 0.5)?;
        if acknowledge {
            change.acknowledged_shared_buses = vec![node.into()];
        }
        store.stage_change(&change)?;
        let started = Instant::now();
        store.apply_staged_change(&change.ulid, 1, None)?;
        times.push(started.elapsed());
        level -= 0.5;
    }
    Ok(times)
}

fn whole_compile(path: &Path) -> Result<Duration> {
    let started = Instant::now();
    muz_score::compile_target(path).map_err(|d| anyhow::anyhow!("{d:?}"))?;
    Ok(started.elapsed())
}

#[test]
fn W_desk_a_track_parameter_apply_on_a_large_spine_piece_does_not_compile_the_whole_piece()
-> Result<()> {
    let (tracks, sections) = (32, 8);
    let notes = tracks * sections * 8 * 8;

    let dir = tempdir()?;
    let root = dir.path();
    write_spine_piece(root, tracks, sections)?;
    let compile = whole_compile(root)?;
    let track = time_applies(root, ".", "t7", -6.0, false)?;
    let text = fs::read_to_string(root.join("part7.mz"))?;
    assert!(text.contains("-> band_bus @ -7.5dB\n"), "{text}");
    // A bus in the spine is fed by every part file: its edits still compile the whole piece.
    let bus = time_applies(root, ".", "band_bus", -1.0, true)?;
    assert!(fs::read_to_string(root.join("spine.mz"))?.contains("-> master @ -2.5dB\n"));

    let single = tempdir()?;
    write_single_file_piece(single.path(), tracks, sections)?;
    let single_compile = whole_compile(&single.path().join("piece.mz"))?;
    let single_track = time_applies(single.path(), "piece.mz", "t7", -6.0, false)?;

    eprintln!(
        "A8 ({tracks} tracks, {notes} notes): spine piece: whole compile {compile:?}, track fader \
         apply {track:?}, spine bus fader apply {bus:?}; one-file piece: whole compile \
         {single_compile:?}, track fader apply {single_track:?}"
    );
    // Two whole-piece compiles per apply before; now two compiles of one part file of 32.
    let fastest = track.iter().min().unwrap();
    assert!(
        *fastest < compile / 2,
        "track fader apply {fastest:?} vs whole-piece compile {compile:?}"
    );
    Ok(())
}

const SPINE: &str = "piece p\nmeter 4/4\ntempo 120bpm\nform a:1\n\
bus band_bus = [comp(ratio = 2)] -> master @ -1dB\n";

fn small_spine_piece(root: &Path) -> Result<()> {
    fs::write(root.join("spine.mz"), SPINE)?;
    fs::write(
        root.join("lead.mz"),
        "part lead in a : Poly { score { | c4:w | } }\n\
         track lead_trk = lead -> synth.studio(cutoff = 1.8kHz) -> band_bus @ -2dB\n",
    )?;
    fs::write(
        root.join("pad.mz"),
        "part pad in a : Poly { score { | e4:w | } }\n\
         track pad_trk = pad -> synth.studio(cutoff = 900Hz) -> band_bus @ -3dB\n",
    )?;
    Ok(())
}

#[test]
fn W_desk_a_track_edit_resolved_against_its_file_still_checks_the_staged_value() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    small_spine_piece(root)?;
    let store = CollaborationStore::open(root)?;
    let stale = fader(&store, root, ".", "lead_trk", -5.0, -4.0)?;
    store.stage_change(&stale)?;
    let err = store.apply_staged_change(&stale.ulid, 1, None).unwrap_err();
    assert!(
        matches!(
            err.downcast_ref::<StoreError>(),
            Some(StoreError::Param {
                source: LensEditError::StaleFromValue { current, .. },
                ..
            }) if (*current + 2.0).abs() < 1e-6
        ),
        "{err:#}"
    );
    assert!(fs::read_to_string(root.join("lead.mz"))?.contains("@ -2dB\n"));
    Ok(())
}

#[test]
fn W_desk_a_spine_bus_edit_still_sees_every_track_feeding_it() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    small_spine_piece(root)?;
    let store = CollaborationStore::open(root)?;
    let bus = fader(&store, root, ".", "band_bus", -1.0, -2.0)?;
    store.stage_change(&bus)?;
    let err = store.apply_staged_change(&bus.ulid, 1, None).unwrap_err();
    match err.downcast_ref::<StoreError>() {
        Some(StoreError::Param {
            source: LensEditError::Guard(LensError::SharedOwnerConflict { affected_parts, .. }),
            ..
        }) => assert_eq!(affected_parts, &["lead".to_owned(), "pad".to_owned()]),
        _ => panic!("{err:#}"),
    }
    Ok(())
}

#[test]
fn W_desk_a_track_edit_narrows_only_to_a_file_the_target_loads() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    small_spine_piece(root)?;
    let store = CollaborationStore::open(root)?;
    // `pad.mz` with its spine does not load `lead.mz`, so it has no `lead_trk` to edit.
    let elsewhere = fader(&store, root, "pad.mz", "lead_trk", -2.0, -4.0)?;
    store.stage_change(&elsewhere)?;
    let err = store
        .apply_staged_change(&elsewhere.ulid, 1, None)
        .unwrap_err();
    assert!(
        matches!(
            err.downcast_ref::<StoreError>(),
            Some(StoreError::MissingAnchor { anchor }) if anchor == "lead_trk"
        ),
        "{err:#}"
    );
    store.discard_staged_change(&elsewhere.ulid)?;
    for target in ["lead.mz", "."] {
        let level = if target == "." { -4.0 } else { -2.0 };
        let change = fader(&store, root, target, "lead_trk", level, level - 2.0)?;
        store.stage_change(&change)?;
        store.apply_staged_change(&change.ulid, 1, None)?;
    }
    assert!(fs::read_to_string(root.join("lead.mz"))?.contains("-> band_bus @ -6dB\n"));
    Ok(())
}

#[test]
fn W_desk_a_track_name_declared_in_two_files_is_still_ambiguous() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    small_spine_piece(root)?;
    fs::write(
        root.join("pad.mz"),
        "part pad in a : Poly { score { | e4:w | } }\n\
         track lead_trk = pad -> synth.studio(cutoff = 900Hz) -> band_bus @ -3dB\n",
    )?;
    let store = CollaborationStore::open(root)?;
    let change = fader(&store, root, ".", "lead_trk", -2.0, -4.0)?;
    store.stage_change(&change)?;
    let err = store
        .apply_staged_change(&change.ulid, 1, None)
        .unwrap_err();
    assert!(
        matches!(
            err.downcast_ref::<StoreError>(),
            Some(StoreError::AmbiguousAnchor { .. } | StoreError::BaseDoesNotCompile { .. })
        ),
        "{err:#}"
    );
    assert!(fs::read_to_string(root.join("lead.mz"))?.contains("@ -2dB\n"));
    Ok(())
}
