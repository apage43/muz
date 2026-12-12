//! Explicit, paced measurements. No clocks or trace buffers in release builds.
use super::*;
use muz_render::testing::{FakePlugin, fake_plugin_loader};
use std::sync::atomic::AtomicUsize;

#[allow(dead_code)]
#[path = "../../../muz-render/examples/session_cost/fixture.rs"]
mod fixture;

struct Trace {
    times: Vec<AtomicU64>,
    count: AtomicUsize,
}

impl Trace {
    fn new() -> Self {
        Self {
            times: (0..8192).map(|_| AtomicU64::new(0)).collect(),
            count: AtomicUsize::new(0),
        }
    }

    // Each trace has one writer. Publish the length after writing the slot.
    fn record(&self, time: Duration) {
        let index = self.count.load(Ordering::Relaxed);
        if let Some(slot) = self.times.get(index) {
            slot.store(time.as_nanos() as u64, Ordering::Relaxed);
            self.count.store(index + 1, Ordering::Release);
        }
    }

    fn report(&self, name: &str, frames: usize) {
        let count = self.count.load(Ordering::Acquire);
        assert!(count > 0 && count < self.times.len());
        let mut times: Vec<_> = self.times[..count]
            .iter()
            .map(|v| v.load(Ordering::Relaxed))
            .collect();
        times.sort_unstable();
        let at = |q: usize| times[(count * q).div_ceil(1000) - 1] as f64 / 1e6;
        let budget = frames as u64 * 1_000_000_000 / u64::from(fixture::RATE);
        let missed = times.iter().filter(|&&t| t > budget).count();
        println!(
            "{name} samples={count} frames={frames} p50_ms={:.6} p999_ms={:.6} max_ms={:.6} over_budget={missed}",
            at(500),
            at(999),
            at(1000)
        );
    }
}

pub(super) struct Probe {
    callback: Trace,
    lag: Trace,
    worker: Trace,
    midi: Trace,
    sent: [AtomicU64; 32],
    origin: Instant,
    low: AtomicUsize,
    bytes: AtomicUsize,
    saved: AtomicUsize,
    skipped: AtomicU64,
}

impl Probe {
    fn new() -> Self {
        Self {
            callback: Trace::new(),
            lag: Trace::new(),
            worker: Trace::new(),
            midi: Trace::new(),
            sent: std::array::from_fn(|_| AtomicU64::new(0)),
            origin: Instant::now(),
            low: AtomicUsize::new(usize::MAX),
            bytes: AtomicUsize::new(0),
            saved: AtomicUsize::new(0),
            skipped: AtomicU64::new(0),
        }
    }

    pub(super) fn period(
        &self,
        start: Instant,
        origin: Instant,
        drained: u64,
        rate: u32,
        remaining: usize,
    ) {
        self.callback.record(start.elapsed());
        self.low.fetch_min(remaining, Ordering::Relaxed);
        let due = Duration::from_secs_f64(drained as f64 / f64::from(rate));
        self.lag
            .record(start.duration_since(origin).saturating_sub(due));
    }

    pub(super) fn gesture(&self) {
        let at = self.midi.count.load(Ordering::Acquire);
        let sent = self.sent[at].load(Ordering::Acquire);
        self.midi.record(
            self.origin
                .elapsed()
                .saturating_sub(Duration::from_nanos(sent)),
        );
    }

    pub(super) fn block(&self, start: Instant, live: &LiveChase) {
        self.worker.record(start.elapsed());
        self.bytes.fetch_max(live.state_bytes, Ordering::Relaxed);
        self.saved
            .fetch_max(live.checkpoint_frames().count(), Ordering::Relaxed);
        self.skipped.fetch_max(live.skipped, Ordering::Relaxed);
    }
}

fn until(mut done: impl FnMut() -> bool) -> Duration {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(15), "engine stalled");
        std::thread::sleep(Duration::from_millis(1));
    }
    start.elapsed()
}

fn session(size: &str, large: bool) -> Result<()> {
    let dir = tempfile::tempdir()?;
    fixture::sample(dir.path())?;
    let source = dir.path().join("piece.mz");
    let f = fixture::Fixture::named(size)?;
    let plugin = FakePlugin::register("test.paced.delay", 64);
    let build = |edit| -> Result<CompiledWorkspace> {
        let mut score = f.score(edit);
        if large {
            score = score.replace("[fx.gain()]", "[fx.delay(time = 0.8s), fx.gain()]");
        }
        std::fs::write(&source, score)?;
        let mut ws = muz_score::compile_target(&source).map_err(|d| anyhow::anyhow!("{d:?}"))?;
        if !large {
            let topology = Arc::make_mut(&mut ws.topology);
            let node = topology.tracks[0].insert_nodes[0];
            let insert = topology
                .devices
                .iter_mut()
                .find(|dev| dev.node_id == node)
                .unwrap();
            insert.spec.category = DeviceCategory::ExternalPlugin;
            insert.plugin_bundle_id = Some("test.paced.delay".into());
        }
        Ok(ws)
    };
    let original = build(fixture::Edit::Base)?;
    let node_id = original.topology.tracks[0].instrument_node.unwrap();
    let edited = build(fixture::Edit::Note)?;
    let engine = EngineHandle::start_with(
        original,
        ScoreTick::ZERO,
        true,
        false,
        None,
        Some(fake_plugin_loader),
    )?;
    assert!(engine.wait_until_ready(Duration::from_secs(10)));
    assert!(large || plugin.activations() > 0);
    let tel = &engine.inner.telemetry;
    engine.send(EngineCmd::SetSeekMode(SeekMode::Exact));
    engine.send(EngineCmd::Play);
    until(|| engine.telemetry().current_frame > 0);
    assert!(tel.probe.set(Probe::new()).is_ok());
    let probe = tel.probe.get().unwrap();
    let wait = |ms| std::thread::sleep(Duration::from_millis(ms));
    wait(1000);
    let seq = engine.load_workspace(Box::new(edited), SwapMode::Gapless);
    let reload = until(|| engine.loaded_seq() == seq);
    wait(1000);
    let tick = |n: i64| ScoreTick(n * CANONICAL_PPQ);
    let counts = |stage: &str| {
        let (periods, missing) = engine.inner.cursors.shortages().unwrap();
        println!("after {stage} short={periods} missing={missing}");
    };
    counts("reload");
    // A slow reload can leave the old playhead inside the target beat.
    // Wait for the worker to publish the seek before reading its progress.
    let fence = tel.completed.load(Ordering::Acquire) + 1;
    engine.send(EngineCmd::SeekTick(tick(6)));
    engine.send(EngineCmd::Fence(fence));
    let seek = until(|| {
        if tel.completed.load(Ordering::Acquire) < fence {
            return false;
        }
        let current = engine.telemetry().current_tick;
        current > tick(6).0 && current < tick(7).0 && !engine.is_catching_up()
    });
    counts("seek");
    wait(1000);
    engine.send(EngineCmd::SetLoop(Some(TickSpan {
        start: tick(11),
        end: tick(14),
    })));
    engine.send(EngineCmd::SetLooping(true));
    let mut previous = engine.telemetry().current_frame;
    until(|| {
        let current = engine.telemetry().current_frame;
        let wrapped = current < previous;
        previous = current;
        wrapped
    });
    let wrap = until(|| engine.telemetry().current_tick > tick(11).0 && !engine.is_catching_up());
    counts("wrap");
    engine.send(EngineCmd::SetLooping(false));
    let send = |index: usize, cmd| {
        probe.sent[index].store(probe.origin.elapsed().as_nanos() as u64, Ordering::Release);
        engine.send(cmd);
    };
    for i in 0..16 {
        let tone_id = DefId(i + 10_000);
        send(
            2 * i as usize,
            EngineCmd::LiveGesture {
                node_id,
                kind: GestureKind::NoteOn {
                    voice_slot: 0,
                    voicing_id: tone_id,
                    tone_id,
                    pitch_midi: 60. + (i % 5) as f64,
                    velocity: 0.6,
                },
            },
        );
        wait(70);
        send(
            2 * i as usize + 1,
            EngineCmd::LiveGesture {
                node_id,
                kind: GestureKind::NoteOff {
                    voice_slot: 0,
                    tone_id,
                    release_velocity: 0.,
                },
            },
        );
        wait(30);
    }
    until(|| probe.callback.count.load(Ordering::Acquire) >= 1100);
    until(|| probe.midi.count.load(Ordering::Acquire) == 32);
    let (short, missing) = engine.inner.cursors.shortages().unwrap();
    let bytes = probe.bytes.load(Ordering::Relaxed);
    let saved = probe.saved.load(Ordering::Relaxed);
    let skipped = probe.skipped.load(Ordering::Relaxed);
    let low = probe.low.load(Ordering::Relaxed);
    println!(
        "session size={size} large={large} reload={reload:?} seek={seek:?} wrap_resume={wrap:?} low={low} short={short} missing={missing} state_bytes={bytes} saved_max={saved} skipped_max={skipped}"
    );
    probe.callback.report("callback", NullSink::BLOCK);
    probe.lag.report("wake_lag", NullSink::BLOCK);
    probe.worker.report("worker", ENGINE_BLOCK_FRAMES);
    probe.midi.report("midi_dispatch", ENGINE_BLOCK_FRAMES);
    if large {
        assert!(bytes > 1 << 20 && (saved > 0 || skipped > 0));
    }
    assert_eq!(engine.take_error(), None);
    engine.shutdown();
    Ok(())
}

#[test]
#[ignore = "paced deadline measurement, run alone without concurrent builds"]
fn paced_deadlines() -> Result<()> {
    for size in ["8", "24", "48", "long"] {
        session(size, false)?;
    }
    session("8", true)
}
