//! One workload per process. See scripts/measure.py for repetition and reports.
mod fixture;
use anyhow::{Result, bail, ensure};
use fixture::{Edit, Fixture, RATE};
use muz_gates::StreamingChecks;
use muz_render::{Capture, CaptureSink};
use muz_render::{
    Checkpoints, PreparedRender, RenderRequest, Selection, StemCaching, song_end_frame,
};
use muz_score::{CompileSession, CompiledWorkspace};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    path::Path,
    time::{Duration, Instant},
};

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.
}

fn rss_kib() -> Result<u64> {
    let status = fs::read_to_string("/proc/self/status")?;
    let field = status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .and_then(|s| s.split_whitespace().next())
        .ok_or_else(|| anyhow::anyhow!("missing Linux VmHWM"))?;
    Ok(field.parse()?)
}

fn compile(session: &mut CompileSession, path: &Path) -> Result<CompiledWorkspace> {
    session
        .compile_target(path)
        .map_err(|d| anyhow::anyhow!("compile failed: {d:?}"))
}

fn build(session: &mut CompileSession, path: &Path, pcm: bool) -> Result<(Value, String)> {
    let start = Instant::now();
    let ws = compile(session, path)?;
    let compile_time = start.elapsed();
    let start = Instant::now();
    let mut render = fixture::prepare(&ws, true)?;
    let preparation = start.elapsed();
    let c = session.last_costs();
    let report = session.last_report();
    let mut data = json!({
        "load_ms": ms(c.load),
        "parse_ms": ms(c.parse),
        "analysis_ms": ms(c.analysis),
        "evaluation_ms": ms(c.evaluation),
        "bindings_ms": ms(c.bindings),
        "parts_ms": ms(c.parts),
        "realization_ms": ms(render.realization_time),
        "routing_ms": ms(c.routing),
        "compile_ms": ms(compile_time),
        "performance_ms": ms(render.performance_time),
        "coverage_ms": ms(render.coverage_time),
        "prepare_ms": ms(preparation),
        "total_ms": ms(compile_time + preparation),
        "source_bytes": c.source_bytes,
        "reparsed": report.reparsed_files.len(),
        "declarations": report.analysis_recomputed.len(),
        "patches": report.patches_recomputed.len(),
        "part_bodies": report.part_bodies_recomputed.len(),
        "peak_kib": rss_kib()?
    });
    // Compare in the same temp directory so locations are significant.
    // Include a digest of the performed events for each destination.
    let events: Vec<_> = render
        .topology
        .devices
        .iter()
        .map(|d| (d.node_id, render.schedule.node_event_digest(d.node_id)))
        .collect();
    let identity = format!("{ws:?}|{:?}|{events:?}", render.warnings);
    if pcm {
        let mut request = RenderRequest::full()
            .checkpoints(Checkpoints::Off)
            .stem_cache(StemCaching::Off);
        request.receipt = true;
        let output = render.render(&request)?;
        ensure!(!output.master.0.is_empty());
        ensure!(
            output
                .master
                .0
                .iter()
                .chain(&output.master.1)
                .all(|v| v.is_finite())
        );
        data["pcm_sha256"] = json!(output.receipt.expect("requested receipt").pcm_sha256);
    }
    Ok((data, format!("{:x}", Sha256::digest(identity))))
}

fn edits(fixture: Fixture, path: &Path, pcm: bool) -> Result<Value> {
    let mut rows = BTreeMap::new();
    for edit in Edit::CHANGES {
        fs::write(path, fixture.score(Edit::Base))?;
        let mut session = CompileSession::new();
        compile(&mut session, path)?;
        fs::write(path, fixture.score(edit))?;
        let (warm, a) = build(&mut session, path, pcm)?;
        let (cold, b) = build(&mut CompileSession::new(), path, pcm)?;
        ensure!(a == b, "{edit:?} warm and cold scores or schedules differ");
        if pcm {
            ensure!(
                warm["pcm_sha256"] == cold["pcm_sha256"],
                "{edit:?} warm and cold masters differ"
            );
        }
        rows.insert(format!("{edit:?}.warm"), warm);
        rows.insert(format!("{edit:?}.cold"), cold);
    }
    Ok(json!(rows))
}

fn live(render: &mut PreparedRender) -> Result<Value> {
    const BLOCK: usize = 256;
    let strips: Vec<_> = render
        .topology
        .tracks
        .iter()
        .filter_map(|t| t.insert_nodes.last().copied().or(t.instrument_node))
        .chain(
            render
                .topology
                .buses
                .iter()
                .filter(|b| b.bus_id != "master")
                .map(|b| b.insert_nodes.last().copied().unwrap_or(b.node_id)),
        )
        .collect();
    let mixes = strips.iter().map(|id| (*id, Default::default())).collect();
    let (mut peaks_l, mut peaks_r) = (vec![0.; strips.len()], vec![0.; strips.len()]);
    let (mut left, mut right) = ([0.; BLOCK], [0.; BLOCK]);
    let mut events = render.schedule.render_events();
    let end = song_end_frame(&render.topology, RATE) as usize;
    let mut ticks = Vec::with_capacity(end.div_ceil(BLOCK));
    let mut peak = 0f32;
    let deadline = BLOCK as f64 * 1000. / f64::from(RATE);
    for frame in (0..end).step_by(BLOCK) {
        let count = BLOCK.min(end - frame);
        let start = Instant::now();
        render
            .executor
            .try_render_block_live(
                &render.schedule.tempo,
                RATE,
                frame as u64,
                count,
                &mut events,
                &mixes,
                &strips,
                &mut left,
                &mut right,
                &mut peaks_l,
                &mut peaks_r,
            )
            .map_err(|e| anyhow::anyhow!("live block: {e:?}"))?;
        ticks.push(ms(start.elapsed()));
        for &v in left[..count].iter().chain(&right[..count]) {
            ensure!(v.is_finite());
            peak = peak.max(v.abs());
        }
    }
    ensure!(peak > 0.);
    ticks.sort_by(f64::total_cmp);
    let p = |q: usize| ticks[(ticks.len() * q).div_ceil(100) - 1];
    Ok(json!({
        "frames": end,
        "blocks": ticks.len(),
        "p50_ms": p(50),
        "p95_ms": p(95),
        "p99_ms": p(99),
        "max_ms": p(100),
        "deadline_ms": deadline,
        "overruns": ticks.iter().filter(|&&n| n > deadline).count(),
        "peak_kib": rss_kib()?
    }))
}

struct TimedAnalysis {
    checks: StreamingChecks,
    elapsed: Duration,
    frames: usize,
}
impl CaptureSink for TimedAnalysis {
    fn streams_master(&self) -> bool {
        true
    }
    fn restart(&mut self) -> std::io::Result<()> {
        self.frames = 0;
        self.checks.restart()
    }
    fn append(&mut self, capture: &Capture, left: &[f32], right: &[f32]) -> std::io::Result<()> {
        if *capture != Capture::Master {
            return Err(std::io::Error::other(
                "unexpected capture for master-only fixture",
            ));
        }
        self.frames += left.len();
        let start = Instant::now();
        self.checks.append("master", left, right)?;
        self.elapsed += start.elapsed();
        Ok(())
    }
}

fn capture(render: &mut PreparedRender) -> Result<Value> {
    let capture = muz_gates::AcousticCapture::for_render(&render.topology, None);
    let request = RenderRequest::full()
        .stems(Selection::Only(capture.tracks))
        .buses(Selection::Only(capture.buses))
        .checkpoints(Checkpoints::Off)
        .stem_cache(StemCaching::Off);
    let prepared = rss_kib()?;
    let start = Instant::now();
    let mut sink = TimedAnalysis {
        checks: StreamingChecks::new(&render.topology, None, RATE, true, &BTreeMap::new())?,
        elapsed: Duration::ZERO,
        frames: 0,
    };
    sink.elapsed = start.elapsed();
    let output = render.render_streamed(&request, &mut sink, &|_| true)?;
    let render_ms = ms(start.elapsed().saturating_sub(sink.elapsed));
    let rendered = rss_kib()?;
    ensure!(
        output.master.0.capacity() == 0
            && output.master.1.capacity() == 0
            && output.stems.is_empty()
            && output.buses.is_empty(),
        "unexpected retained PCM"
    );
    ensure!(sink.frames as u64 == output.end_frame + output.tail_frames);
    let bytes = output
        .stems
        .values()
        .chain(output.buses.values())
        .map(|(l, r)| (l.capacity() + r.capacity()) * size_of::<f32>())
        .sum::<usize>();
    let start = Instant::now();
    let metrics = sink.checks.finish(output.start_frame)?;
    let values: Vec<_> = metrics.iter().skip(1).map(|row| row.value).collect();
    let check_ms = ms(sink.elapsed + start.elapsed());
    ensure!(
        metrics.len() == 10
            && metrics[0].value == values[2]
            && values.iter().all(|v| v.is_finite()),
        "invalid acoustic fixture"
    );
    Ok(json!({
        "frames": sink.frames,
        "stem_bytes": bytes,
        "master_bytes": (output.master.0.capacity()+output.master.1.capacity())*size_of::<f32>(),
        "render_ms": render_ms,
        "check_ms": check_ms,
        "prepared_kib": prepared,
        "rendered_kib": rendered,
        "peak_kib": rss_kib()?.max(prepared).max(rendered),
        "true_peak": metrics[0].value,
        "telemetry": values
    }))
}

fn run(f: Fixture, work: &str) -> Result<Value> {
    let dir = tempfile::tempdir()?;
    fixture::sample(dir.path())?;
    let path = dir.path().join("piece.mz");
    if matches!(work, "edits" | "verify-edits") {
        return edits(f, &path, work == "verify-edits");
    }
    fs::write(&path, f.score(Edit::Base))?;
    let ws = compile(&mut CompileSession::new(), &path)?;
    ensure!(ws.topology.tracks.len() == f.tracks);
    let mut render = fixture::prepare(&ws, work != "live")?;
    if f.long {
        ensure!(song_end_frame(&render.topology, RATE) == 240 * u64::from(RATE));
    }
    match work {
        "capture" => capture(&mut render),
        "live" => live(&mut render),
        _ => bail!("expected edits, verify-edits, capture or live"),
    }
}
fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    ensure!(
        args.len() == 3,
        "session_cost <8|24|48|long|generated> <edits|verify-edits|capture|live>"
    );
    println!("{}", run(Fixture::named(&args[1])?, &args[2])?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_reuse_unchanged_declarations_and_match_a_cold_schedule() -> Result<()> {
        let result = run(Fixture::named("8")?, "edits")?;
        assert_eq!(result["Comment.warm"]["declarations"], 0);
        assert_eq!(result["Comment.warm"]["reparsed"], 1);
        assert!(result["Comment.cold"]["declarations"].as_u64().unwrap() > 0);
        assert!(result["Table.warm"]["patches"].as_u64().unwrap() > 0);
        assert!(result["Note.warm"]["part_bodies"].as_u64().unwrap() > 0);
        for row in result.as_object().unwrap().values() {
            let stages = [
                "load_ms",
                "parse_ms",
                "analysis_ms",
                "evaluation_ms",
                "routing_ms",
            ]
            .iter()
            .map(|name| row[*name].as_f64().unwrap())
            .sum::<f64>();
            assert!(
                row["bindings_ms"].as_f64().unwrap() + row["parts_ms"].as_f64().unwrap()
                    <= row["evaluation_ms"].as_f64().unwrap()
            );
            assert!(
                row["realization_ms"].as_f64().unwrap() <= row["performance_ms"].as_f64().unwrap()
            );
            assert!(stages <= row["compile_ms"].as_f64().unwrap());
            assert!(row["source_bytes"].as_u64().unwrap() > 0);
        }
        Ok(())
    }

    #[test]
    fn workloads_have_the_expected_layers_and_lengths() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fixture::sample(dir.path())?;
        let path = dir.path().join("score.mz");
        for size in ["8", "24", "48", "long", "generated"] {
            let f = Fixture::named(size)?;
            fs::write(&path, f.score(Edit::Base))?;
            let ws = compile(&mut CompileSession::new(), &path)?;
            let tracks = &ws.topology.tracks;
            assert_eq!(tracks.len(), f.tracks);
            assert_eq!(tracks[0].part_id, tracks[1].part_id);
            assert_eq!(ws.topology.gates.len(), 1);
            assert_eq!(ws.topology.gates[0].target, "master");
            let frames = song_end_frame(&ws.topology, RATE);
            if f.long {
                assert_eq!(frames, 240 * u64::from(RATE));
            } else {
                assert!(frames > 15 * u64::from(RATE) && frames < 16 * u64::from(RATE));
            }
        }
        Ok(())
    }
}
