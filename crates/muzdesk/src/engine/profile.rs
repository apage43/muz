//! Paced headless measurement of the desk producer and stereo output ring. The sink takes
//! [`RING_ASSUMED_CALLBACK_FRAMES`] at a time in real time, as an audio device would, and the
//! producer fills the ring only as deep as it does for a device, so a stalled block shows up
//! as an underrun just as it would be heard.
use super::*;

pub struct DeskBlockProfile {
    pub block_ms: Vec<f64>,
    /// The frame each block of `block_ms` started at.
    pub block_frames: Vec<u64>,
    /// The sum of the per-node compute times in each block of `block_ms`, in microseconds.
    pub block_node_us: Vec<u64>,
    pub sink_underruns: u64,
    /// Live checkpoints held at the end, and those given up for lack of ring headroom.
    pub checkpoints: (usize, u64),
    pub missing_frames: u64,
    pub warm_seconds: f64,
    pub cached_blocks: u64,
    pub nodes: Vec<(NodeId, String, u64, u32, u32)>,
    pub waves: Vec<muz_graph::WaveTiming>,
    pub warm_diff: Option<(f64, f64, f64)>,
}

pub fn profile_workspace(ws: CompiledWorkspace, warm: bool) -> Result<DeskBlockProfile> {
    let (producer, mut consumer) = rtrb::RingBuffer::new(RING_CAPACITY_FRAMES);
    let cursors = Arc::new(PcmRingCursors::new(RING_CAPACITY_FRAMES as u64));
    let telemetry = Arc::new(SharedTelemetry::new(Default::default(), String::new()));
    let vocal_playing_flag = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::new(AtomicBool::new(false));
    let load_seq = Arc::new(AtomicU64::new(1));
    let (cmd_tx, cmd_rx) = mpsc::channel::<EngineCmd>();
    let (loader_tx, loader_rx) = mpsc::channel::<LoaderMsg>();
    let (frozen_reaper, retired_frozen) = rtrb::RingBuffer::new(64);
    let loader_vocal = vocal_playing_flag.clone();
    let loader_stop = stop_flag.clone();
    let loader_seq = load_seq.clone();
    let loader_handle = std::thread::Builder::new()
        .name("mz-profile-loader".into())
        .spawn(move || {
            run_loader_reaper_thread(
                loader_rx,
                retired_frozen,
                cmd_tx,
                loader_seq,
                DEFAULT_SAMPLE_RATE,
                loader_vocal,
                loader_stop,
                None,
                None,
            );
        })?;
    let _ = loader_tx.send(LoaderMsg::Prepare {
        seq: 1,
        ws: Box::new(ws),
        is_initial: true,
        mode: SwapMode::Seek(ScoreTick::ZERO),
        mix: None,
        frozen: Default::default(),
    });

    let mut worker = EngineWorker::new(
        DEFAULT_SAMPLE_RATE,
        producer,
        cursors.clone(),
        telemetry,
        None,
        false,
        vocal_playing_flag,
        loader_tx.clone(),
        load_seq,
        frozen_reaper,
    );
    if let Ok(cmd) = cmd_rx.recv() {
        worker.handle_cmd(cmd);
    }
    anyhow::ensure!(worker.executor.is_some());
    if let Some(error) = worker.telemetry.take_error() {
        anyhow::bail!(error);
    }
    // Exercise the same opening mixer and transport commands as the desk UI.
    worker.handle_cmd(EngineCmd::SetLooping(false));
    worker.handle_cmd(EngineCmd::SetLoop(None));
    let mix = crate::mix::compute_live_mix_state(&worker.topo, &[]);
    worker.handle_cmd(EngineCmd::SetAllMix {
        overrides: mix.overrides,
        muted_edges: mix.muted_edges,
    });
    let mut reference = warm.then(|| (Vec::new(), Vec::new()));
    let warm_seconds = if let Some((l, r)) = &mut reference {
        let start = Instant::now();
        while let Some(frame) = worker.warm_next {
            if !worker.warm_one() {
                break;
            }
            let n = (worker.warm_next.unwrap() - frame) as usize;
            l.extend_from_slice(&worker.out_l[..n]);
            r.extend_from_slice(&worker.out_r[..n]);
        }
        start.elapsed().as_secs_f64()
    } else {
        0.
    };
    let exec = worker.executor.as_mut().unwrap();
    exec.start_wave_profile();
    worker.profile_nodes = true;
    let devices: BTreeMap<_, _> = worker
        .topo
        .devices
        .iter()
        .map(|d| (d.node_id, d.spec.type_id.clone()))
        .collect();
    let mut nodes: Vec<_> = exec
        .node_micros()
        .iter()
        .map(|&(id, _)| (id, devices[&id].clone(), 0_u64, 0_u32, 0_u32))
        .collect();
    worker.handle_cmd(EngineCmd::Play);
    let total = worker.total_frames;
    let mut block_ms = Vec::with_capacity(total.div_ceil(ENGINE_BLOCK_FRAMES as u64) as usize);
    let mut block_frames = Vec::with_capacity(block_ms.capacity());
    let mut block_node_us = Vec::with_capacity(block_ms.capacity());
    // The engine keeps playing past the score's end until its tail goes quiet; the sink
    // drains that tail unpaced until the producer stops.
    let producer_done = Arc::new(AtomicBool::new(false));
    let sink_done = producer_done.clone();
    let sink = std::thread::Builder::new()
        .name("mz-profile-sink".into())
        .spawn(move || {
            let start = Instant::now();
            let mut received = 0;
            let mut demand = 0_u64;
            let mut underruns = 0;
            let mut missing = 0;
            while received < total {
                let n = (total - received).min(RING_ASSUMED_CALLBACK_FRAMES as u64);
                demand += n;
                let due =
                    start + Duration::from_secs_f64(demand as f64 / f64::from(DEFAULT_SAMPLE_RATE));
                if let Some(wait) = due.checked_duration_since(Instant::now()) {
                    std::thread::sleep(wait);
                }
                let mut read = 0;
                while read < n && consumer.pop().is_ok() {
                    read += 1;
                }
                if read < n {
                    underruns += 1;
                    missing += n - read;
                }
                cursors.commit_read(read);
                received += read;
            }
            while !sink_done.load(Ordering::Acquire) {
                let mut read = 0;
                while consumer.pop().is_ok() {
                    read += 1;
                }
                cursors.commit_read(read);
                std::thread::sleep(Duration::from_millis(2));
            }
            (underruns, missing)
        })?;
    let (mut peak, mut error, mut power) = (0.0_f64, 0., 0.);
    while worker.playing {
        let free = worker.producer.slots();
        if free < ENGINE_BLOCK_FRAMES
            || RING_CAPACITY_FRAMES.saturating_sub(free) >= worker.fill_target()
        {
            std::thread::sleep(Duration::from_millis(1));
            continue;
        }
        let frame = worker.current_frame as usize;
        let start = Instant::now();
        worker.render_one_block();
        block_ms.push(start.elapsed().as_secs_f64() * 1000.);
        block_frames.push(frame as u64);
        if let Some((l, r)) = &reference
            && !l.is_empty()
        {
            let end = (frame + ENGINE_BLOCK_FRAMES).min(l.len());
            for (out, old) in [(&worker.out_l, l), (&worker.out_r, r)] {
                for (&x, &y) in out.iter().zip(&old[frame..end]) {
                    let d = f64::from(x) - f64::from(y);
                    peak = peak.max(d.abs());
                    error += d * d;
                    power += f64::from(y).powi(2);
                }
            }
        }
        let mut node_sum = 0;
        for (entry, &(_, us)) in nodes
            .iter_mut()
            .zip(worker.executor.as_ref().unwrap().node_micros())
        {
            node_sum += u64::from(us);
            entry.2 += u64::from(us);
            entry.3 = entry.3.max(us);
            entry.4 += u32::from(
                u64::from(us) * u64::from(DEFAULT_SAMPLE_RATE)
                    > 1_000_000 * ENGINE_BLOCK_FRAMES as u64,
            );
        }
        block_node_us.push(node_sum);
    }
    producer_done.store(true, Ordering::Release);
    let (sink_underruns, missing_frames) = sink.join().unwrap();
    let cached_blocks = worker.audition_cache.hits().map(|(_, n)| n).sum();
    let checkpoints = (worker.live.checkpoint_frames().count(), worker.live.skipped);
    let waves = worker.executor.as_ref().unwrap().wave_times().to_vec();
    drop(worker);
    let _ = loader_tx.send(LoaderMsg::Shutdown);
    let _ = loader_handle.join();
    Ok(DeskBlockProfile {
        block_ms,
        block_frames,
        block_node_us,
        sink_underruns,
        checkpoints,
        missing_frames,
        warm_seconds,
        cached_blocks,
        nodes,
        waves,
        warm_diff: reference.filter(|(l, _)| !l.is_empty()).map(|(l, _)| {
            (
                peak,
                (error / (l.len() as f64 * 2.)).sqrt(),
                if error == 0. {
                    f64::INFINITY
                } else {
                    10. * (power / error).log10()
                },
            )
        }),
    })
}
