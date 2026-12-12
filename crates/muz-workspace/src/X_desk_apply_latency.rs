//! Apply latency on a large multi-file piece (A8). `X_desk_apply_latency_report` is the
//! measurement the documentation quotes; run it on a release build:
//!
//! ```text
//! cargo test --release -p muz-workspace X_desk_apply_latency_report -- --ignored --nocapture
//! ```

use crate::{CollaborationStore, generate_ulid};
use anyhow::Result;
use muz_proto::*;
use muz_types::{BoundaryPolicy, CANONICAL_PPQ, OccurrencePath, ParamIdx, ScoreTick, TickSpan};
use std::fmt::Write as _;
use std::path::Path;
use std::time::{Duration, Instant};
use tempfile::tempdir;

pub(crate) const TRACKS: usize = 32;
pub(crate) const SECTIONS: usize = 8;

fn part_file(t: usize) -> Result<String> {
    let pitches = ["c4", "d4", "e4", "g4", "a4", "c5", "e5", "g4"];
    let mut src = String::new();
    for s in 0..SECTIONS {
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
    let device = if t == 0 {
        "tone()".to_owned()
    } else {
        format!("synth.studio(cutoff = {}Hz)", 900 + t)
    };
    writeln!(
        src,
        "track t{t} = p{t} -> {device} -> [eq(), comp(ratio = 2)] -> band_bus @ -6dB"
    )?;
    Ok(src)
}

/// A spine-first piece: `spine.mz` (form, a patch, a `let`, two buses) and `TRACKS` part files
/// of `SECTIONS` eight-bar sections each.
pub(crate) fn write_piece(root: &Path) -> Result<()> {
    let mut spine = String::from("piece big\nmeter 4/4\ntempo 120bpm\nform");
    for s in 0..SECTIONS {
        write!(spine, " s{s}:8")?;
    }
    spine.push_str(
        "\nlet verb_mix = 0.3\n\
         patch tone(cutoff: Freq = 1.2kHz) : Instrument {\n  node o = osc.saw(note.freq)\n  \
         node f = filter.svf_lp(o, cutoff, q = 0.7)\n  \
         out stereo(f * env.adsr(5ms, 80ms, 60%, 120ms) * note.vel)\n}\n\
         bus verb = [fx(\"fx.reverb\", { mix: verb_mix })] -> master @ -8dB\n\
         bus band_bus = [comp(ratio = 2)] -> master @ -1dB\n",
    );
    std::fs::write(root.join("spine.mz"), spine)?;
    for t in 0..TRACKS {
        std::fs::write(root.join(format!("part{t}.mz")), part_file(t)?)?;
    }
    Ok(())
}

pub(crate) fn record(
    store: &CollaborationStore,
    target: &str,
    mutation: ChangeMutation,
) -> Result<ChangeRecord> {
    let mut record = ChangeRecord::new(
        generate_ulid(),
        store.revision()?,
        store.base_digest(Some(target))?,
        "latency",
        vec![mutation],
    );
    record.target_file = Some(target.into());
    record.acknowledged_shared_buses = vec!["band_bus".into(), "verb".into()];
    Ok(record)
}

pub(crate) fn param(node: &str, id: &str, from: f32, to: f32) -> ChangeMutation {
    ChangeMutation::Param(ParamOverrideOp {
        scope: None,
        node_path: node.into(),
        param: ParamIdx(0),
        param_id: id.into(),
        from_value: from,
        to_value: to,
    })
}

/// A one-bar override of part `p{track}` in the first section, as compiled from `target`.
pub(crate) fn score_edit(root: &Path, target: &str, track: usize, pitch: i16) -> ChangeMutation {
    let ws = muz_score::compile_target(&root.join(target)).expect("piece compiles");
    let part = format!("p{track}");
    let section = &ws.topology.spine.sections[0];
    let start = section.span.start.0;
    let bar = CANONICAL_PPQ * 4;
    let hash = ws.parts[&part]
        .score
        .events
        .iter()
        .find(|e| matches!(e, muz_score::ScoreEvent::Voicing { at, .. } if at.0 == start))
        .expect("first note")
        .semantic_hash();
    ChangeMutation::Score(ScoreOverrideOp {
        part_id: part,
        occurrence: OccurrencePath(vec![section.id.clone()]),
        span: TickSpan {
            start: ScoreTick(start),
            end: ScoreTick(start + bar),
        },
        space: SketchCoordinateSpace::Chromatic,
        mode: ScoreOverrideMode::QuantizedScore,
        boundary_policy: BoundaryPolicy::ClipIncomingSustainsAtStart,
        notes: vec![SketchNoteAtom {
            at: ScoreTick(start),
            dur: ScoreTick(bar),
            coordinate: pitch,
            accidental_semitones: 0,
            octave: 4,
            velocity: 0.8,
            origin_hash: Some(hash),
        }],
        asset_rel_path: None,
    })
}

/// Stage and apply `mutation` (built fresh for each of `runs` applies) and time each apply.
pub(crate) fn time_applies(
    store: &CollaborationStore,
    target: &str,
    runs: usize,
    mut mutation: impl FnMut(usize) -> ChangeMutation,
) -> Result<Vec<Duration>> {
    let mut times = Vec::new();
    for run in 0..runs {
        let change = record(store, target, mutation(run))?;
        store.stage_change(&change)?;
        let started = Instant::now();
        store.apply_staged_change(&change.ulid, 1, None)?;
        times.push(started.elapsed());
    }
    Ok(times)
}

fn summary(times: &[Duration]) -> String {
    let mut sorted = times.to_vec();
    sorted.sort();
    format!(
        "min {:.1} ms, median {:.1} ms",
        sorted[0].as_secs_f64() * 1e3,
        sorted[sorted.len() / 2].as_secs_f64() * 1e3
    )
}

#[test]
#[ignore = "measurement; run on a release build with --ignored --nocapture"]
fn X_desk_apply_latency_report() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    write_piece(root)?;
    let started = Instant::now();
    muz_score::compile_target(root).map_err(|d| anyhow::anyhow!("{d:?}"))?;
    let cold = started.elapsed();
    let store = CollaborationStore::open(root)?;
    let runs = 5;
    let step = |base: f32| move |run: usize| base - 0.5 * run as f32;
    let track = time_applies(&store, ".", runs, |r| {
        param("t7", "gain_db", step(-6.0)(r), step(-6.0)(r) - 0.5)
    })?;
    let bus = time_applies(&store, ".", runs, |r| {
        param("band_bus", "gain_db", step(-1.0)(r), step(-1.0)(r) - 0.5)
    })?;
    let let_edit = time_applies(&store, ".", runs, |r| {
        let from = 0.3 + 0.05 * r as f32;
        param("verb_mix", "value", from, from + 0.05)
    })?;
    let patch = time_applies(&store, ".", runs, |r| {
        let from = 1200.0 + 100.0 * r as f32;
        param("tone", "cutoff", from, from + 100.0)
    })?;
    let score_file = time_applies(&store, "part7.mz", runs, |r| {
        score_edit(root, "part7.mz", 7, 60 + r as i16)
    })?;
    let score_dir = time_applies(&store, ".", runs, |r| {
        score_edit(root, ".", 9, 60 + r as i16)
    })?;
    // `mz apply` without a daemon opens the store for one apply: nothing is memoised yet.
    let mut cold_bus = Vec::new();
    for r in 0..runs {
        let store = CollaborationStore::open(root)?;
        let from = -3.5 - 0.5 * r as f32;
        cold_bus.extend(time_applies(&store, ".", 1, |_| {
            param("band_bus", "gain_db", from, from - 0.5)
        })?);
    }
    eprintln!(
        "A8 apply latency, spine piece of {TRACKS} part files x {SECTIONS} sections \
         ({} notes); cold whole-piece compile {:.1} ms\n  track fader (part file): {}\n  \
         spine bus fader: {}\n  spine let: {}\n  spine patch default: {}\n  score override \
         (part file target): {}\n  score override (piece target): {}\n  spine bus fader, store opened for the apply: {}",
        TRACKS * SECTIONS * 64,
        cold.as_secs_f64() * 1e3,
        summary(&track),
        summary(&bus),
        summary(&let_edit),
        summary(&patch),
        summary(&score_file),
        summary(&score_dir),
        summary(&cold_bus),
    );
    Ok(())
}

#[test]
fn X_desk_the_store_recompiles_an_edited_piece_through_its_compile_session() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    write_piece(root)?;
    let store = CollaborationStore::open(root)?;
    for (from, to) in [(-1.0, -1.5), (-1.5, -2.0)] {
        time_applies(&store, ".", 1, |_| param("band_bus", "gain_db", from, to))?;
        // The read-back compile of the edited piece reparsed only the edited spine; every other
        // file came from the session the base compile filled.
        let sessions = store.compiles.lock().unwrap();
        let report = sessions[Path::new("")].last_report();
        assert_eq!(report.reparsed_files.len(), 1, "{report:?}");
        assert!(report.reparsed_files[0].ends_with("spine.mz"), "{report:?}");
        assert!(report.patches_recomputed.is_empty(), "{report:?}");
    }
    Ok(())
}
