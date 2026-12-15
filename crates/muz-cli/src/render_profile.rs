use anyhow::Result;
use muz_graph::{GraphError, GraphExecutor};
use muz_render::{PreparedRender, song_end_frame};
use muz_types::SessionTopology;
use std::{collections::BTreeMap, time::Instant};

fn profile_error(error: GraphError) -> anyhow::Error {
    anyhow::anyhow!("profiling render failed: {error:?}")
}

/// Renders the piece block by block as the live engine does and prints
/// per-block, per-wave and per-node timings.
pub(super) fn measure(prepared: &mut PreparedRender, full: bool, audition: bool) -> Result<()> {
    const BLOCK: usize = 256;
    let rate = prepared.sample_rate;
    let topology = &prepared.topology;
    let schedule = &prepared.schedule;
    let cache = prepared.audition.as_ref();
    let executor = &mut prepared.executor;
    let end = song_end_frame(topology, rate);
    let frames = if full {
        end
    } else {
        end.min(u64::from(rate) * 30)
    };
    if frames == 0 {
        return Ok(());
    }
    let blocks = frames.div_ceil(BLOCK as u64) as usize;
    let mut times = Vec::with_capacity(blocks);
    let mut totals = vec![(0_u64, 0_u32, 0_u32); executor.node_micros().len()];
    let strips: Vec<_> = topology
        .tracks
        .iter()
        .filter_map(|t| t.insert_nodes.last().copied().or(t.instrument_node))
        .chain(
            topology
                .buses
                .iter()
                .filter(|b| b.bus_id != "master")
                .map(|b| b.insert_nodes.last().copied().unwrap_or(b.node_id)),
        )
        .take(64)
        .collect();
    let mixes = strips.iter().map(|id| (*id, Default::default())).collect();
    let mut pl = vec![0.; strips.len()];
    let mut pr = pl.clone();
    let mut left = [0.; BLOCK];
    let mut right = [0.; BLOCK];
    let mut emit = schedule.render_events();
    let reference = audition.then(|| {
        let start = Instant::now();
        let pcm = executor
            .try_render_scheduled(schedule, rate, 0, frames as usize)
            .map_err(profile_error)?;
        eprintln!("warm_s={:.6}", start.elapsed().as_secs_f64());
        executor.reset_all(rate);
        Ok::<_, anyhow::Error>(pcm)
    });
    let reference = reference.transpose()?;
    let (mut peak_diff, mut error, mut power) = (0.0_f64, 0.0, 0.0);
    executor.start_wave_profile();
    let start = Instant::now();
    for b in 0..blocks {
        if audition {
            let deadline =
                start + std::time::Duration::from_secs_f64((b * BLOCK) as f64 / f64::from(rate));
            if let Some(wait) = deadline.checked_duration_since(Instant::now()) {
                std::thread::sleep(wait);
            }
        }
        let t = Instant::now();
        executor
            .try_render_block_live(
                &schedule.tempo,
                rate,
                (b * BLOCK) as u64,
                ((frames as usize) - b * BLOCK).min(BLOCK),
                &mut emit,
                &mixes,
                &strips,
                &mut left,
                &mut right,
                &mut pl,
                &mut pr,
            )
            .map_err(profile_error)?;
        times.push(t.elapsed().as_secs_f64() * 1000.);
        if let Some((ref_l, ref_r)) = &reference {
            let pos = b * BLOCK;
            let n = (frames as usize - pos).min(BLOCK);
            for (out, captured) in [(&left, ref_l), (&right, ref_r)] {
                for (&a, &b) in out[..n].iter().zip(&captured[pos..pos + n]) {
                    let d = f64::from(a) - f64::from(b);
                    peak_diff = peak_diff.max(d.abs());
                    error += d * d;
                    power += f64::from(b).powi(2);
                }
            }
        }
        for (sum, &(_, micros)) in totals.iter_mut().zip(executor.node_micros()) {
            sum.0 += u64::from(micros);
            sum.1 = sum.1.max(micros);
            sum.2 += u32::from(u64::from(micros) * u64::from(rate) > BLOCK as u64 * 1_000_000);
        }
    }
    let wall = start.elapsed();
    times.sort_by(f64::total_cmp);
    let mean = times.iter().sum::<f64>() / blocks as f64;
    let deadline = BLOCK as f64 * 1000. / f64::from(rate);
    let overruns = times.iter().filter(|&&ms| ms > deadline).count();
    let percentile = |p: usize| times[(blocks * p).div_ceil(100) - 1];
    eprintln!(
        "blocks={blocks} wall_s={:.6} mean_ms={mean:.6} p50_ms={:.6} p95_ms={:.6} p99_ms={:.6} max_ms={:.6} overruns={overruns}",
        wall.as_secs_f64(),
        percentile(50),
        percentile(95),
        percentile(99),
        times[blocks - 1]
    );
    if reference.is_some() {
        eprintln!(
            "warm_max_diff={peak_diff:e} rms_diff={:e} snr_db={:.3}",
            (error / (2. * frames as f64)).sqrt(),
            10. * (power / error).log10()
        );
    }
    if let Some(cache) = cache {
        for (id, hits) in cache.hits() {
            eprintln!("cached_node={} hit_blocks={hits}", id.0);
        }
    }
    for (wave, t) in executor.wave_times().iter().enumerate() {
        eprintln!(
            "wave={wave} elapsed_s={:.6} join_s={:.6}",
            t.elapsed.as_secs_f64(),
            t.join.as_secs_f64()
        );
    }
    let devices: BTreeMap<_, _> = topology
        .devices
        .iter()
        .map(|d| (d.node_id, d.spec.type_id.as_str()))
        .collect();
    let mut nodes = Vec::new();
    let mut types = BTreeMap::new();
    for (&(id, _), (micros, peak, overruns)) in executor.node_micros().iter().zip(totals) {
        let ty = devices[&id];
        nodes.push((id, ty, micros, peak, overruns));
        *types.entry(ty).or_insert(0_u64) += micros;
    }
    nodes.sort_by_key(|n| std::cmp::Reverse(n.2));
    for (id, ty, micros, peak, overruns) in nodes.into_iter().take(20) {
        eprintln!(
            "node={} type={ty} compute_us={micros} max_us={peak} overruns={overruns}",
            id.0
        );
    }
    let mut types: Vec<_> = types.into_iter().collect();
    types.sort_by_key(|t| std::cmp::Reverse(t.1));
    for (ty, micros) in types.into_iter().take(20) {
        eprintln!("type={ty} compute_us={micros}");
    }
    Ok(())
}

#[cfg(feature = "desk")]
pub(super) fn report_desk(mut stats: muzdesk::engine::DeskBlockProfile) -> anyhow::Result<()> {
    for (i, wave) in stats.waves.iter().enumerate() {
        eprintln!(
            "wave={i} elapsed_s={:.6} join_s={:.6}",
            wave.elapsed.as_secs_f64(),
            wave.join.as_secs_f64()
        );
    }
    if let Some((peak, rms, snr)) = stats.warm_diff {
        eprintln!("warm_max_diff={peak:e} rms_diff={rms:e} snr_db={snr:.3}");
    }
    let mut types = BTreeMap::new();
    stats.nodes.sort_by_key(|row| std::cmp::Reverse(row.2));
    for (_, ty, us, _, _) in &stats.nodes {
        *types.entry(ty).or_insert(0_u64) += us;
    }
    for (id, ty, us, max, over) in stats.nodes.iter().take(20) {
        eprintln!(
            "node={} type={ty} compute_us={us} max_us={max} overruns={over}",
            id.0
        );
    }
    let mut types: Vec<_> = types.into_iter().collect();
    types.sort_by_key(|row| std::cmp::Reverse(row.1));
    for (ty, us) in types.into_iter().take(20) {
        eprintln!("type={ty} compute_us={us}");
    }
    let budget_ms = 256000. / 48000.;
    let mut slowest: Vec<usize> = (0..stats.block_ms.len()).collect();
    slowest.sort_by(|&a, &b| stats.block_ms[b].total_cmp(&stats.block_ms[a]));
    for &i in slowest.iter().take(40) {
        eprintln!(
            "slow_block at_s={:.3} ms={:.3} node_sum_ms={:.3}",
            stats.block_frames[i] as f64 / 48000.,
            stats.block_ms[i],
            stats.block_node_us[i] as f64 / 1000.
        );
    }
    let over_node_sum = stats
        .block_node_us
        .iter()
        .filter(|&&us| us as f64 / 1000. > budget_ms)
        .count();
    eprintln!("blocks_with_node_sum_over_budget={over_node_sum}");
    eprintln!(
        "live_checkpoints_held={} live_checkpoints_skipped={}",
        stats.checkpoints.0, stats.checkpoints.1
    );
    let times = &mut stats.block_ms;
    times.sort_by(f64::total_cmp);
    let n = times.len();
    let p = |pct: usize| times[(n * pct).div_ceil(100) - 1];
    let mean = times.iter().sum::<f64>() / n as f64;
    let overruns = times.iter().filter(|&&v| v > budget_ms).count();
    crate::cli_output::report(format_args!(
        "blocks={n} mean_ms={mean:.6} p50_ms={:.6} p95_ms={:.6} p99_ms={:.6} max_ms={:.6} overruns={overruns} sink_underruns={} missing_frames={} warm_s={:.6} cached_blocks={}",
        p(50),
        p(95),
        p(99),
        p(100),
        stats.sink_underruns,
        stats.missing_frames,
        stats.warm_seconds,
        stats.cached_blocks
    ))
}

pub(super) fn offline(executor: &GraphExecutor, topology: &SessionTopology) {
    for (id, elapsed, wait) in executor.offline_stage_times() {
        eprintln!(
            "stage_node={} elapsed_s={:.6} wait_s={:.6}",
            id.0,
            elapsed.as_secs_f64(),
            wait.as_secs_f64()
        );
    }
    let devices: BTreeMap<_, _> = topology
        .devices
        .iter()
        .map(|d| (d.node_id, d.spec.type_id.as_str()))
        .collect();
    let mut totals: Vec<_> = executor.node_totals().collect();
    totals.sort_by_key(|&(_, us, _)| std::cmp::Reverse(us));
    let mut types = BTreeMap::new();
    for &(id, us, _) in &totals {
        *types.entry(devices[&id]).or_insert(0_u64) += us;
    }
    for (id, us, peak) in totals.into_iter().take(20) {
        eprintln!(
            "node={} type={} compute_us={us} max_us={peak}",
            id.0, devices[&id]
        );
    }
    let mut types: Vec<_> = types.into_iter().collect();
    types.sort_by_key(|&(_, us)| std::cmp::Reverse(us));
    for (ty, us) in types.into_iter().take(20) {
        eprintln!("type={ty} compute_us={us}");
    }
}
