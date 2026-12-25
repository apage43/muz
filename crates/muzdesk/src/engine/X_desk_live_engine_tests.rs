//! The desk's live engine driven block by block on the test thread: latency-compensated
//! automation, exact seeks that keep held notes, failures reported instead of panicking,
//! sampled CPU meters and real-time setup of the DSP threads. Nothing reaches a device.

use super::*;
use muz_rt::ProcessStatus;

const HELD_PIECE: &str = r#"piece desk_live_held
meter 4/4
tempo 120bpm
key C major
form main:4

part pad in main : Poly {
  score {
    | c4:16 |
  }
}

part bass in main : Mono {
  score {
    | c2:h g2:h | c2:h g2:h | c2:h g2:h | c2:h g2:h |
  }
}

track pad_trk = pad -> synth.studio() -> master @ -6.0dB
track bass_trk = bass -> synth.studio() -> master @ -6.0dB
"#;

/// A step on an automated gain after `inserts`.
fn gain_step_piece(name: &str, inserts: &str) -> String {
    format!(
        r#"piece {name}
meter 4/4
tempo 120bpm
key C major
form a:1
tail 0.05s

patch hold() : Instrument {{
  node env = env.adsr(0ms, 1ms, 100%, 5ms)
  out stereo(osc.sine(note.freq) * env * note.vel * 0.2)
}}
part pa in a : Mono {{
  score {{ | c5:w | }}
}}
track ta = pa -> hold() -> [{inserts}fx("fx.gain", {{ gain_db: 0dB, invert: false }})] -> master @ 0dB
automate ta.gain.gain_db = curve([[0beats, -60], [1beats, 0]], "step")
"#
    )
}

struct Harness {
    worker: EngineWorker,
    consumer: rtrb::Consumer<OutputFrame>,
    _loader: mpsc::Receiver<LoaderMsg>,
    retired_frozen: rtrb::Consumer<RetiredFrozen>,
}

fn harness() -> Harness {
    let (producer, consumer) = rtrb::RingBuffer::new(RING_CAPACITY_FRAMES);
    let cursors = Arc::new(PcmRingCursors::new(RING_CAPACITY_FRAMES as u64));
    let telemetry = Arc::new(SharedTelemetry::new(Default::default(), String::new()));
    let (loader_tx, loader_rx) = mpsc::channel();
    let (frozen_reaper, retired_frozen) = rtrb::RingBuffer::new(64);
    let mut worker = EngineWorker::new(
        DEFAULT_SAMPLE_RATE,
        producer,
        cursors,
        telemetry,
        None,
        false,
        Arc::new(AtomicBool::new(false)),
        loader_tx,
        Arc::new(AtomicU64::new(0)),
        frozen_reaper,
    );
    // `take` empties the ring after every block, so no save could ever wait for room.
    worker.checkpoint_ring_guard = false;
    // These tests hold seeks to sample-identical playback; pre-roll seeks have their own.
    worker.live.set_mode(SeekMode::Exact, DEFAULT_SAMPLE_RATE);
    Harness {
        worker,
        consumer,
        _loader: loader_rx,
        retired_frozen,
    }
}

fn compile(name: &str, src: &str) -> CompiledWorkspace {
    compile_source_str(&format!("{name}.mz"), src).expect("test piece compiles")
}

fn prepared(h: &Harness, ws: &CompiledWorkspace, seq: u64) -> PreparedRevision {
    let built = build_revision(
        ws,
        DEFAULT_SAMPLE_RATE,
        &h.worker.vocal_playing_flag,
        None,
        None,
    );
    assert!(built.plugins.is_none());
    assert!(built.executor.is_some(), "{:?}", built.warnings);
    PreparedRevision {
        seq,
        is_initial: seq == 1,
        // Only the first revision of a session places the playhead.
        mode: if seq == 1 {
            SwapMode::Seek(ScoreTick::ZERO)
        } else {
            SwapMode::Gapless
        },
        mix: None,
        frozen: frozen_input_slots(&built.topo),
        topo: built.topo,
        executor: built.executor,
        plugins: None,
        restart_slots: built.restart_slots,
        schedule: built.schedule,
        audition_cache: built.audition_cache,
        strip_nodes: built.strip_nodes,
        total_frames: built.total_frames,
        warnings: built.warnings,
    }
}

fn loaded(ws: &CompiledWorkspace) -> Harness {
    let mut h = harness();
    let prep = prepared(&h, ws, 1);
    h.worker.swap_prepared(Box::new(prep));
    h
}

impl Harness {
    fn connect_desk(
        &self,
        ws: &CompiledWorkspace,
    ) -> (crate::DeskState, mpsc::Receiver<EngineCmd>) {
        let mut desk =
            crate::DeskState::from_compiled_workspace(ws.clone(), None, None, true, String::new());
        let (cmd_tx, commands) = mpsc::channel();
        self.worker
            .requested_load_seq
            .store(self.worker.telemetry.loaded_seq(), Ordering::Release);
        desk.services.engine = Some(EngineHandle {
            inner: Arc::new(EngineInner {
                remote: None,
                sample_rate: self.worker.sample_rate,
                cmd_tx,
                loader_tx: self.worker.loader_tx.clone(),
                load_seq: self.worker.requested_load_seq.clone(),
                telemetry: self.worker.telemetry.clone(),
                cursors: self.worker.cursors.clone(),
                silent: true,
                stop_flag: Arc::new(AtomicBool::new(false)),
                worker: Mutex::new(None),
                loader: Mutex::new(None),
                sink: Mutex::new(None),
            }),
        });
        (desk, commands)
    }

    fn drain_commands(&mut self, commands: &mpsc::Receiver<EngineCmd>) {
        for command in commands.try_iter() {
            self.worker.handle_cmd(command);
        }
    }
}

/// Renders until `frames` frames were pushed and returns their left channel.
fn take(h: &mut Harness, frames: usize) -> Vec<f32> {
    take_samples(h, frames, |[left, _]| left)
}

fn take_samples<T>(h: &mut Harness, frames: usize, select: impl Fn([f32; 2]) -> T) -> Vec<T> {
    let mut out = Vec::with_capacity(frames);
    for _ in 0..frames * 4 / ENGINE_BLOCK_FRAMES + 64 {
        if out.len() >= frames {
            break;
        }
        h.worker.render_one_block();
        while let Ok(frame) = h.consumer.pop() {
            out.push(select(frame.samples));
        }
    }
    assert!(out.len() >= frames, "only {} of {frames} frames", out.len());
    out.truncate(frames);
    out
}

/// Plays `frames` the way an audio device does: the producer fills the ring to its target
/// depth, then a callback's worth is taken.
fn play_paced(h: &mut Harness, frames: usize) {
    let mut taken = 0;
    for _ in 0..frames * 4 / ENGINE_BLOCK_FRAMES + 64 {
        if taken >= frames {
            return;
        }
        let free = h.worker.producer.slots();
        if free >= ENGINE_BLOCK_FRAMES && RING_CAPACITY_FRAMES - free < h.worker.fill_target() {
            h.worker.render_one_block();
            continue;
        }
        for _ in 0..RING_ASSUMED_CALLBACK_FRAMES {
            if h.consumer.pop().is_err() {
                break;
            }
            taken += 1;
        }
    }
    assert!(taken >= frames, "only {taken} of {frames} frames");
}

fn first_above(x: &[f32], level: f32) -> usize {
    x.iter()
        .position(|v| v.abs() > level)
        .expect("signal rises")
}

// ---------------------------------------------------------------- L3

#[test]
fn X_desk_live_automation_behind_a_latent_insert_follows_its_audio() {
    let dry = compile("au_dry", &gain_step_piece("au_dry", ""));
    let limited = compile(
        "au_lim",
        &gain_step_piece(
            "au_lim",
            r#"fx("fx.limiter", { ceiling_db: 0dB, release_ms: 60ms, lookahead_ms: 5ms, gain_db: 0dB }), "#,
        ),
    );
    let mut a = loaded(&dry);
    let mut b = loaded(&limited);
    let latency = b.worker.executor.as_ref().unwrap().total_latency_frames() as usize;
    assert!(latency > 0, "the limiter looks ahead");
    a.worker.handle_cmd(EngineCmd::Play);
    b.worker.handle_cmd(EngineCmd::Play);
    let a = take(&mut a, 30_000);
    let b = take(&mut b, 30_000);
    let (dry_rise, limited_rise) = (first_above(&a, 0.02), first_above(&b, 0.02));
    assert!(dry_rise >= 24_000, "the step is at beat 1 ({dry_rise})");
    assert_eq!(
        limited_rise,
        dry_rise + latency,
        "the gain step reaches the gain with the audio it belongs to"
    );
    for i in dry_rise..dry_rise + 2_000 {
        assert!((a[i] - b[i + latency]).abs() < 1e-3, "frame {i}");
    }
}

// ---------------------------------------------------------------- held-note seek chase

#[test]
fn X_desk_a_seek_continues_held_notes_instead_of_restriking() {
    let ws = compile("desk_live_held", HELD_PIECE);
    let mut reference = loaded(&ws);
    reference.worker.handle_cmd(EngineCmd::Play);
    let continuous = take(&mut reference, 200_000);

    let mut seeker = loaded(&ws);
    // Into the second bar: the pad's tied note has been sounding for two seconds.
    let tick = ScoreTick(CANONICAL_PPQ * 4 + CANONICAL_PPQ / 3);
    seeker.worker.handle_cmd(EngineCmd::SeekTick(tick));
    let at = seeker.worker.current_frame as usize;
    assert!(at > 96_000 && at + 20_000 < continuous.len(), "{at}");
    assert!(
        continuous[at..at + 2_000].iter().any(|x| x.abs() > 1e-3),
        "the pad sounds at the seek point"
    );
    seeker.worker.handle_cmd(EngineCmd::Play);
    let resumed = take(&mut seeker, 20_000);
    assert_eq!(seeker.worker.live.last_start, Some(0), "nothing saved yet");
    let worst = resumed
        .iter()
        .zip(&continuous[at..])
        .map(|(x, y)| (x - y).abs())
        .fold(0.0_f32, f32::max);
    assert!(
        worst < 1e-6,
        "a seek sounds what playing from the start sounds there (worst {worst})"
    );
}

#[test]
fn X_desk_seeking_back_restores_a_checkpoint_and_resuming_is_exact() {
    let ws = compile("desk_live_held", HELD_PIECE);
    let mut reference = loaded(&ws);
    reference.worker.handle_cmd(EngineCmd::Play);
    let continuous = take(&mut reference, 160_000);

    let mut h = loaded(&ws);
    h.worker.live.interval = ENGINE_BLOCK_FRAMES as u64 * 64;
    h.worker.handle_cmd(EngineCmd::Play);
    take(&mut h, 150_000);
    assert!(h.worker.live.checkpoint_frames().count() > 4);

    let tick = ScoreTick(CANONICAL_PPQ * 4 + CANONICAL_PPQ / 5);
    h.worker.handle_cmd(EngineCmd::SeekTick(tick));
    let at = h.worker.current_frame as usize;
    let resumed = take(&mut h, 4_000);
    let start = h.worker.live.last_start.expect("caught up");
    assert!(
        start > 0 && start as usize <= at && at - start as usize <= 64 * ENGINE_BLOCK_FRAMES,
        "restored from the checkpoint before {at}, not frame zero ({start})"
    );
    assert_eq!(resumed[..], continuous[at..at + 4_000]);

    // Pause keeps the stream as a checkpoint; resuming continues it exactly.
    h.worker.handle_cmd(EngineCmd::Pause);
    let paused_at = h.worker.current_frame as usize;
    h.worker.handle_cmd(EngineCmd::Play);
    let resumed = take(&mut h, 2_000);
    assert_eq!(h.worker.live.last_start, Some(paused_at as u64));
    assert_eq!(resumed[..], continuous[paused_at..paused_at + 2_000]);
}

#[test]
fn X_desk_a_live_checkpoint_waits_until_the_ring_covers_its_save() {
    let ws = compile("desk_live_held", HELD_PIECE);
    let interval = ENGINE_BLOCK_FRAMES as u64 * 64;

    let mut paced = loaded(&ws);
    paced.worker.checkpoint_ring_guard = true;
    paced.worker.live.interval = interval;
    paced.worker.handle_cmd(EngineCmd::Play);
    play_paced(&mut paced, 100_000);
    assert!(paced.worker.live.checkpoint_frames().count() > 4);
    assert_eq!(paced.worker.live.skipped, 0);

    // A sink that empties the ring after every block never leaves room for a save.
    let mut drained = loaded(&ws);
    drained.worker.checkpoint_ring_guard = true;
    drained.worker.live.interval = interval;
    drained.worker.handle_cmd(EngineCmd::Play);
    take(&mut drained, 100_000);
    assert_eq!(drained.worker.live.checkpoint_frames().count(), 0);
    assert!(drained.worker.live.skipped > 4);
}

#[test]
fn X_desk_a_reload_mid_playback_is_staged_until_it_reaches_the_playhead() {
    let ws = compile("desk_live_held", HELD_PIECE);
    let mut h = loaded(&ws);
    h.worker.handle_cmd(EngineCmd::Play);
    take(&mut h, 50_000);
    let generation = h.worker.telemetry.loaded_generation();
    let next = prepared(&h, &ws, 2);
    h.worker.swap_prepared(Box::new(next));
    assert!(h.worker.staged.is_some(), "the old revision keeps playing");
    assert_eq!(h.worker.telemetry.loaded_generation(), generation);
    while h.worker.staged.is_some() {
        assert!(h.worker.staged_step(Duration::from_millis(50)));
    }
    assert_eq!(h.worker.telemetry.loaded_generation(), generation + 1);
    assert!(h.worker.fading_out.is_some(), "crossfaded in");
    assert!(h.worker.live.is_exact_at(h.worker.current_frame));
    take(&mut h, 2_000);
}

// ---------------------------------------------------------------- L6

/// Panics on its first block, as a broken kernel would.
struct Exploding(NodeId);
impl SnapshotBlob for Exploding {
    fn snapshot_byte_len(&self) -> usize {
        0
    }
    fn write_snapshot(&self, _: u32, _: &mut [u8]) -> Result<usize, SnapshotError> {
        Ok(0)
    }
    fn read_snapshot(&mut self, _: u32, _: &[u8]) -> Result<(), SnapshotError> {
        Ok(())
    }
}
impl AudioKernel for Exploding {
    fn node_id(&self) -> NodeId {
        self.0
    }
    fn horizon(&self) -> RenderHorizon {
        RenderHorizon::ExactFiniteHistory { frames: 0 }
    }
    fn reset(&mut self, _: u32) {}
    fn process(
        &mut self,
        _: TransportSlice,
        _: &[GestureEvent],
        _: &mut AudioBlock<'_>,
    ) -> ProcessStatus {
        panic!("synthetic kernel failure");
    }
}

/// Busy for a measurable time every block.
struct Busy(NodeId);
impl SnapshotBlob for Busy {
    fn snapshot_byte_len(&self) -> usize {
        0
    }
    fn write_snapshot(&self, _: u32, _: &mut [u8]) -> Result<usize, SnapshotError> {
        Ok(0)
    }
    fn read_snapshot(&mut self, _: u32, _: &[u8]) -> Result<(), SnapshotError> {
        Ok(())
    }
}
impl AudioKernel for Busy {
    fn node_id(&self) -> NodeId {
        self.0
    }
    fn horizon(&self) -> RenderHorizon {
        RenderHorizon::ExactFiniteHistory { frames: 0 }
    }
    fn reset(&mut self, _: u32) {}
    fn process(
        &mut self,
        _: TransportSlice,
        _: &[GestureEvent],
        _: &mut AudioBlock<'_>,
    ) -> ProcessStatus {
        let until = Instant::now() + Duration::from_micros(300);
        while Instant::now() < until {
            std::hint::spin_loop();
        }
        ProcessStatus::SOUNDING
    }
}

fn instrument_of(h: &Harness, track: &str) -> NodeId {
    h.worker
        .topo
        .tracks
        .iter()
        .find(|t| t.track_id == track)
        .and_then(|t| t.instrument_node)
        .expect("track instrument")
}

#[test]
fn X_desk_a_kernel_panic_in_live_playback_is_reported_not_fatal() {
    let ws = compile("desk_live_held", HELD_PIECE);
    let mut h = loaded(&ws);
    let node = instrument_of(&h, "pad_trk");
    let path = h
        .worker
        .topo
        .devices
        .iter()
        .find(|d| d.node_id == node)
        .unwrap()
        .path
        .clone();
    let exec = h.worker.executor.as_mut().unwrap();
    let _ = exec.replace_kernel(node, Box::new(Exploding(node)));
    h.worker.handle_cmd(EngineCmd::Play);
    for _ in 0..4 {
        h.worker.render_one_block();
    }
    assert!(
        h.worker.executor.is_none(),
        "the failed revision is retired"
    );
    assert!(!h.worker.playing);
    let error = h.worker.telemetry.take_error().expect("reported");
    assert!(
        error.contains("panicked") && error.contains(&path),
        "{error}"
    );
}

#[test]
fn X_desk_node_cpu_meters_are_sampled_not_timed_every_block() {
    let ws = compile("desk_live_held", HELD_PIECE);
    let mut h = loaded(&ws);
    let node = instrument_of(&h, "bass_trk");
    let exec = h.worker.executor.as_mut().unwrap();
    let _ = exec.replace_kernel(node, Box::new(Busy(node)));
    h.worker.handle_cmd(EngineCmd::Play);
    // The first block catches up to frame zero and renders; it is a sampled block.
    h.worker.render_one_block();
    let sampled = h.worker.smooth_node_cpu[&node];
    assert!(sampled > 0.0, "the sampled block measured the busy node");
    for block in 1..NODE_CPU_SAMPLE_BLOCKS {
        h.worker.render_one_block();
        assert_eq!(
            h.worker.smooth_node_cpu[&node], sampled,
            "block {block} ran without node clocks"
        );
        assert!(
            h.worker
                .executor
                .as_ref()
                .unwrap()
                .node_micros()
                .iter()
                .all(|&(_, us)| us == 0)
        );
    }
    h.worker.render_one_block();
    assert_ne!(h.worker.smooth_node_cpu[&node], sampled, "sampled again");
}

#[test]
fn X_desk_dsp_workers_ask_for_the_producers_scheduling() {
    // Four tracks, so the graph runs chains on workers on a multi-core machine.
    let src = r#"piece desk_live_wide
meter 4/4
tempo 120bpm
key C major
form main:1

part a in main : Mono { score { | c3:w | } }
part b in main : Mono { score { | e3:w | } }
part c in main : Mono { score { | g3:w | } }
part d in main : Mono { score { | c4:w | } }

track ta = a -> synth.studio() -> master @ -6.0dB
track tb = b -> synth.studio() -> master @ -6.0dB
track tc = c -> synth.studio() -> master @ -6.0dB
track td = d -> synth.studio() -> master @ -6.0dB
"#;
    let ws = compile("desk_live_wide", src);
    let telemetry = Arc::new(SharedTelemetry::new(Default::default(), String::new()));
    let setup = dsp_worker_setup(telemetry.clone());
    let flag = Arc::new(AtomicBool::new(false));
    let built = build_revision(&ws, DEFAULT_SAMPLE_RATE, &flag, None, Some(&setup));
    assert!(built.executor.is_some());
    let deadline = Instant::now() + Duration::from_secs(10);
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    while cores > 1
        && telemetry.dsp_realtime() == RealtimeScheduling::NotRequested
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(5));
    }
    match telemetry.dsp_realtime() {
        RealtimeScheduling::Fifo { priority } => assert!(priority > 0),
        RealtimeScheduling::Denied { errno, .. } => {
            assert!(
                errno == libc::EPERM || errno == libc::EINVAL,
                "errno {errno}"
            );
        }
        RealtimeScheduling::Unsupported => {
            #[cfg(target_os = "linux")]
            panic!("Linux has SCHED_FIFO");
        }
        RealtimeScheduling::NotRequested => {
            assert_eq!(cores, 1, "every DSP worker was asked to promote itself");
        }
    }
    drop(built);

    // The producer thread flushes subnormals for its whole life; silent sessions never
    // ask for real-time scheduling.
    let (sched, flushing) = std::thread::spawn(|| {
        let sched = engine_thread_setup(true);
        (sched, muz_graph::denormal_flush_enabled())
    })
    .join()
    .unwrap();
    assert_eq!(sched, RealtimeScheduling::NotRequested);
    if cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) {
        assert!(flushing);
    }
}

const KNOB_PIECE: &str = r#"piece desk_live_knob
meter 4/4
tempo 120bpm
key C major
form a:2

patch hold() : Instrument {
  node env = env.adsr(0ms, 1ms, 100%, 5ms)
  out stereo(osc.sine(note.freq) * env * note.vel * 0.2)
}
part pa in a : Mono {
  score { | c5:8 | }
}
track ta = pa -> hold() -> [fx("fx.gain", { gain_db: 0dB, invert: false })] -> master @ 0dB
"#;

fn gain_address(h: &Harness) -> (NodeId, ParamIdx) {
    h.worker
        .topo
        .devices
        .iter()
        .find_map(|d| {
            let p = d.spec.params.iter().find(|p| p.id == "gain_db")?;
            (d.spec.type_id == "fx.gain").then_some((d.node_id, p.index))
        })
        .expect("gain insert")
}

#[test]
fn X_desk_only_successful_state_transfer_retires_earlier_knob_moves() {
    let mut h = loaded(&compile("desk_live_knob", KNOB_PIECE));
    let (node, param) = gain_address(&h);
    let other = h.worker.topo.tracks[0].instrument_node.unwrap();
    let worker = &mut h.worker;
    worker.live_params.insert((node, param), -12.0);
    worker.live_params.insert((other, param), -3.0);

    for success in [false, true] {
        let transfer = plugin_control::StateTransfer::new(node);
        worker.plugin_stop = Some(transfer.clone());
        assert!(worker.plugin_state_busy());
        assert_eq!(worker.live_params[&(node, param)], -12.0);
        transfer.complete(success);
        assert!(!worker.plugin_state_busy());
        assert_eq!(worker.live_params.contains_key(&(node, param)), !success);
        assert_eq!(worker.live_params[&(other, param)], -3.0);
    }
    worker.handle_cmd(EngineCmd::SetDeviceParam {
        node_id: node,
        param,
        value: -6.0,
    });
    assert!(!worker.plugin_state_busy());
    assert_eq!(worker.live_params[&(node, param)], -6.0);
}

#[test]
fn X_desk_a_knob_moved_live_survives_a_seek() {
    let ws = compile("desk_live_knob", KNOB_PIECE);
    let mut h = loaded(&ws);
    let (node, param) = gain_address(&h);
    h.worker.handle_cmd(EngineCmd::Play);
    let loud = take(&mut h, 12_000);
    assert!(loud[6_000..].iter().any(|x| x.abs() > 0.1));
    h.worker.handle_cmd(EngineCmd::SetDeviceParam {
        node_id: node,
        param,
        value: -60.0,
    });
    let quiet = take(&mut h, 12_000);
    assert!(
        quiet[6_000..].iter().all(|x| x.abs() < 1e-3),
        "the knob took"
    );

    h.worker
        .handle_cmd(EngineCmd::SeekTick(ScoreTick(CANONICAL_PPQ / 2)));
    let after_seek = take(&mut h, 6_000);
    assert!(
        after_seek.iter().all(|x| x.abs() < 1e-3),
        "the restored state gets the knob's value again"
    );
}

#[test]
fn X_desk_live_wire_recompile_seek_ramp_and_loop_match_local_stereo_bits() {
    let src = KNOB_PIECE.replace("-> master @ 0dB", "-> master @ 0dB, pan = -0.35");
    let ws = compile("desk_live_knob", &src);
    let local = loaded(&ws);
    // Resolve the address only once, as Desk does before sending the command.
    let (node_id, param) = gain_address(&local);
    let image = serde_json::to_vec(&ws.source.image()).unwrap();
    let rebuilt = muz_score::CompileSession::new()
        .compile_image(&serde_json::from_slice(&image).unwrap())
        .unwrap();

    let trace = |mut h: Harness, wire: bool| {
        let send = |h: &mut Harness, cmd| {
            let cmd = if wire {
                let action = remote::action(cmd, h.worker.playing).unwrap();
                let bytes = serde_json::to_vec(&action).unwrap();
                let decoded: muz_proto::live::Action<remote::Effect> =
                    serde_json::from_slice(&bytes).unwrap();
                remote::local_command(&decoded).unwrap()
            } else {
                cmd
            };
            h.worker.handle_cmd(cmd);
        };

        // Override the harness default first so losing the exact-seek control fails.
        send(&mut h, EngineCmd::SetSeekMode(SeekMode::PreRoll));
        assert_eq!(h.worker.live.mode(), SeekMode::PreRoll);
        send(&mut h, EngineCmd::SetSeekMode(SeekMode::Exact));
        assert_eq!(h.worker.live.mode(), SeekMode::Exact);
        send(
            &mut h,
            EngineCmd::SetLoop(Some(TickSpan {
                start: ScoreTick(CANONICAL_PPQ),
                end: ScoreTick(2 * CANONICAL_PPQ),
            })),
        );
        send(&mut h, EngineCmd::SetLooping(true));
        assert_eq!(h.worker.loop_frames, Some((24_000, 48_000)));
        send(
            &mut h,
            EngineCmd::SeekTick(ScoreTick(4 * CANONICAL_PPQ / 3)),
        );
        assert_eq!(h.worker.current_frame, 32_000);
        send(&mut h, EngineCmd::Play);
        let mut pcm = take_samples(&mut h, 2048, std::convert::identity);
        assert!(pcm.iter().any(|[l, r]| l.abs() > 0.05 && l != r));

        send(
            &mut h,
            EngineCmd::SetDeviceParam {
                node_id,
                param,
                value: -30.25,
            },
        );
        let (node, event) = h.worker.pending_gestures.last().unwrap();
        assert_eq!(*node, node_id);
        assert_eq!(
            event.kind,
            GestureKind::ParamLinearRamp {
                param,
                target: -30.25,
                duration_frames: 960,
            }
        );
        // Render the complete ramp and 4096 frames beyond the first wrap.
        pcm.extend(take_samples(
            &mut h,
            16_000 - 2048 + 4096,
            std::convert::identity,
        ));
        assert_eq!(h.worker.current_frame, 24_000 + 4096);
        assert!(pcm[4096..16_000].iter().flatten().all(|x| x.abs() < 0.01));
        assert!(pcm[16_000..].iter().flatten().any(|x| x.abs() > 1e-4));
        send(&mut h, EngineCmd::Pause);
        assert!(!h.worker.playing);
        pcm
    };

    let reference = trace(local, false);
    let replay = trace(loaded(&rebuilt), true);
    assert_eq!(reference.len(), replay.len());
    for (i, (a, b)) in reference.iter().zip(&replay).enumerate() {
        assert_eq!(a.map(f32::to_bits), b.map(f32::to_bits), "stereo frame {i}");
    }
}

// ---------------------------------------------------------------- verification variations

#[test]
fn X_desk_a_loop_wrap_continues_from_the_loop_start_state() {
    let ws = compile("desk_live_held", HELD_PIECE);
    let mut reference = loaded(&ws);
    reference.worker.handle_cmd(EngineCmd::Play);
    let continuous = take(&mut reference, 200_000);

    let mut h = loaded(&ws);
    // Loop the second bar: the pad's tied note sounds across both ends of the loop.
    h.worker.handle_cmd(EngineCmd::SetLoop(Some(TickSpan {
        start: ScoreTick(CANONICAL_PPQ * 4),
        end: ScoreTick(CANONICAL_PPQ * 8),
    })));
    h.worker.handle_cmd(EngineCmd::SetLooping(true));
    let (loop_start, loop_end) = h.worker.loop_frames.expect("loop set");
    let (loop_start, loop_end) = (loop_start as usize, loop_end as usize);
    h.worker.handle_cmd(EngineCmd::Play);
    let played = take(&mut h, loop_end + 20_000);
    assert_eq!(played[..loop_end], continuous[..loop_end]);
    let worst = played[loop_end..]
        .iter()
        .zip(&continuous[loop_start..])
        .map(|(x, y)| (x - y).abs())
        .fold(0.0_f32, f32::max);
    assert!(
        worst < 1e-6,
        "the second pass sounds what the first did, held pad included (worst {worst})"
    );
}

// ---------------------------------------------------------------- pre-roll seeks

fn rms_db(x: &[f32]) -> f64 {
    let power = x.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>() / x.len() as f64;
    10.0 * power.max(1e-20).log10()
}

#[test]
fn X_desk_a_pre_roll_seek_renders_only_the_pre_roll_and_keeps_held_notes() {
    let ws = compile("desk_live_held", HELD_PIECE);
    let mut reference = loaded(&ws);
    reference.worker.handle_cmd(EngineCmd::Play);
    let continuous = take(&mut reference, 340_000);

    let mut seeker = loaded(&ws);
    seeker
        .worker
        .handle_cmd(EngineCmd::SetSeekMode(SeekMode::PreRoll));
    // Into the last bar: the pad's tied note has been sounding for six seconds.
    let tick = ScoreTick(CANONICAL_PPQ * 12 + CANONICAL_PPQ / 3);
    seeker.worker.handle_cmd(EngineCmd::SeekTick(tick));
    let at = seeker.worker.current_frame;
    seeker.worker.handle_cmd(EngineCmd::Play);
    let resumed = take(&mut seeker, 40_000);
    let pre_roll_start = at - LIVE_PRE_ROLL_SECS * u64::from(DEFAULT_SAMPLE_RATE);
    assert_eq!(
        seeker.worker.live.last_start,
        Some(pre_roll_start - pre_roll_start % ENGINE_BLOCK_FRAMES as u64),
        "the seek rendered from the pre-roll start, not from frame zero"
    );
    let at = at as usize;
    let exact = &continuous[at..at + 40_000];
    let (heard, expected) = (rms_db(&resumed), rms_db(exact));
    assert!(
        (heard - expected).abs() < 0.5,
        "the held pad and bass are chased into the pre-roll ({heard:.2} dB, exact {expected:.2} dB)"
    );
}

#[test]
fn X_desk_pre_roll_mode_saves_nothing_while_playing() {
    let ws = compile("desk_live_held", HELD_PIECE);
    let mut h = loaded(&ws);
    h.worker
        .handle_cmd(EngineCmd::SetSeekMode(SeekMode::PreRoll));
    assert_eq!(h.worker.live.interval, 0);
    h.worker.handle_cmd(EngineCmd::Play);
    take(&mut h, 300_000);
    assert_eq!(h.worker.live.checkpoint_frames().count(), 0);
}

#[test]
fn X_desk_a_loop_wrap_in_pre_roll_mode_restores_the_loop_start() {
    let ws = compile("desk_live_held", HELD_PIECE);
    let mut reference = loaded(&ws);
    reference.worker.handle_cmd(EngineCmd::Play);
    let continuous = take(&mut reference, 400_000);

    let mut h = loaded(&ws);
    h.worker
        .handle_cmd(EngineCmd::SetSeekMode(SeekMode::PreRoll));
    // Loop the last bar, more than a pre-roll after the start.
    h.worker.handle_cmd(EngineCmd::SetLoop(Some(TickSpan {
        start: ScoreTick(CANONICAL_PPQ * 12),
        end: ScoreTick(CANONICAL_PPQ * 16),
    })));
    h.worker.handle_cmd(EngineCmd::SetLooping(true));
    let (loop_start, loop_end) = h.worker.loop_frames.expect("loop set");
    let (loop_start, loop_end) = (loop_start as usize, loop_end as usize);
    h.worker.handle_cmd(EngineCmd::Play);
    let played = take(&mut h, loop_end + 20_000);
    assert_eq!(played[..loop_end], continuous[..loop_end]);
    assert_eq!(
        played[loop_end..],
        continuous[loop_start..loop_start + 20_000],
        "the wrap restores the state saved at the loop start instead of pre-rolling"
    );
}

#[test]
fn X_desk_a_kernel_panic_while_catching_up_to_a_seek_is_reported_not_fatal() {
    let ws = compile("desk_live_held", HELD_PIECE);
    let mut h = loaded(&ws);
    let node = instrument_of(&h, "bass_trk");
    let exec = h.worker.executor.as_mut().unwrap();
    let _ = exec.replace_kernel(node, Box::new(Exploding(node)));
    h.worker
        .handle_cmd(EngineCmd::SeekTick(ScoreTick(CANONICAL_PPQ * 6)));
    // Idle catch-up to the playhead renders the score without output, and fails there.
    while h.worker.executor.is_some() && h.worker.idle_step() {}
    assert!(
        h.worker.executor.is_none(),
        "the failed revision is retired"
    );
    let error = h.worker.telemetry.take_error().expect("reported");
    assert!(error.contains("panicked"), "{error}");
    // The engine keeps running (silence) and a play request does not bring it down.
    h.worker.handle_cmd(EngineCmd::Play);
    for _ in 0..4 {
        h.worker.render_one_block();
    }
}

#[test]
fn X_desk_a_staged_revision_that_fails_names_its_own_device() {
    let ws = compile("desk_live_held", HELD_PIECE);
    let mut h = loaded(&ws);
    let fader = *ws.topology.tracks[0].insert_nodes.last().unwrap();
    let surviving_pcm = Arc::new((vec![0.125; 96_000], vec![0.125; 96_000]));
    let surviving_mix = LiveMixOverride::from_db_delta(-6.0, 0.0, true);
    h.worker.handle_cmd(EngineCmd::SetFrozenInput(
        fader,
        Some(FrozenInput {
            pcm: surviving_pcm.clone(),
            captured: Arc::new(BTreeSet::new()),
        }),
    ));
    h.worker.handle_cmd(EngineCmd::SetTrackMix {
        node_id: fader,
        mix: surviving_mix,
    });
    h.worker.handle_cmd(EngineCmd::Play);
    take(&mut h, 20_000);
    // The reload adds a track with an insert, so its graph has nodes the playing one lacks.
    let edited = HELD_PIECE.replace(
        "track pad_trk",
        "part lead in main : Mono { score { | c5:w | c5:w | c5:w | c5:w | } }\n\
         track lead_trk = lead -> synth.studio() -> [fx(\"fx.gain\", { gain_db: 0dB, invert: false })] -> master @ -6.0dB\n\
         track pad_trk",
    );
    let ws2 = compile("desk_live_held", &edited);
    let mut next = prepared(&h, &ws2, 2);
    next.mix = Some(LiveMixState::default());
    let (node, path) = next
        .topo
        .devices
        .iter()
        .filter(|d| !h.worker.topo.devices.iter().any(|o| o.node_id == d.node_id))
        .map(|d| (d.node_id, d.path.clone()))
        .next_back()
        .expect("a node only the reload has");
    let exec = next.executor.as_mut().unwrap();
    let _ = exec.replace_kernel(node, Box::new(Exploding(node)));
    h.worker.swap_prepared(Box::new(next));
    assert!(h.worker.staged.is_some());
    while h.worker.staged.is_some() {
        h.worker.staged_step(Duration::from_millis(50));
    }
    let error = h.worker.telemetry.take_error().expect("reported");
    assert!(error.contains(&format!("`{path}`")), "{error}");
    assert_eq!(h.worker.telemetry.loaded_seq(), 1);
    assert_eq!(
        h.worker.telemetry.failed_load_seq.load(Ordering::Acquire),
        2
    );
    assert_eq!(h.worker.telemetry.loaded_generation(), 1);
    assert_eq!(h.worker.mix_overrides.get(&fader), Some(&surviving_mix));
    assert!(Arc::ptr_eq(
        &h.worker.frozen_inputs[fader.0 as usize]
            .as_ref()
            .unwrap()
            .pcm,
        &surviving_pcm,
    ));
    assert!(
        h.worker.playing && h.worker.executor.is_some(),
        "the playing revision carries on"
    );
    take(&mut h, 2_000);
}

#[test]
fn cached_bounce_swaps_at_the_current_frame_and_seeks_and_loops_on_its_tempo_map() {
    let workspace = compile("bounce-clock", &gain_step_piece("probe", ""));
    let mut h = loaded(&workspace);
    let rate = h.worker.sample_rate;
    let mut spine = workspace.topology.spine.clone();
    spine.sections[0].tempo = muz_types::TempoCurve::ConstantBpm(60.0);
    let start = u64::from(rate);
    let samples: Vec<_> = (0..rate * 2).map(|i| i as f32 / rate as f32).collect();
    let mut bounce = BouncePlayback::new(start, Arc::new((samples.clone(), samples)), rate, &spine);
    bounce.record_id = 18;

    h.worker.current_frame = start + 17;
    h.worker.playing = true;
    h.worker
        .handle_cmd(EngineCmd::SetCachedBounce(Some(bounce)));
    assert_eq!(h.worker.current_frame, start + 17);
    h.worker.render_one_block();
    let (desk, _) = h.connect_desk(&workspace);
    let engine = desk.services.engine.as_ref().unwrap();
    assert_eq!(engine.last_output(), OutputSource::Idle);
    let mut out = [0.0; 2];
    h.worker
        .telemetry
        .write_device::<true>(&mut h.consumer, &mut out, 2);
    assert_eq!(out, [17.0 / rate as f32; 2]);
    assert_eq!(engine.last_output(), OutputSource::Bounce(18));
    assert_eq!(engine.heard(), 0);
    while h.consumer.pop().is_ok() {}

    let beat_two = ScoreTick(CANONICAL_PPQ * 2);
    h.worker.handle_cmd(EngineCmd::SeekTick(beat_two));
    assert_eq!(h.worker.current_frame, start * 2);
    assert_eq!(h.worker.tick_at_playhead(), beat_two);

    let next = prepared(&h, &workspace, 2);
    h.worker.swap_prepared(Box::new(next));
    assert_eq!(h.worker.current_frame, start * 2);
    assert_eq!(h.worker.tick_at_playhead(), beat_two);
    let two_frames = ScoreTick(CANONICAL_PPQ * 2 / i64::from(rate));
    let span = TickSpan {
        start: beat_two,
        end: ScoreTick(beat_two.0 + two_frames.0),
    };
    h.worker.handle_cmd(EngineCmd::SetLoop(Some(span)));
    h.worker.handle_cmd(EngineCmd::SetLooping(true));
    h.worker.render_one_block();
    assert_eq!(h.consumer.pop().unwrap().samples, [1.0; 2]);
    assert_eq!(
        h.consumer.pop().unwrap().samples,
        [(rate + 1) as f32 / rate as f32; 2]
    );
    assert_eq!(h.consumer.pop().unwrap().samples, [1.0; 2]);
    assert_eq!(h.worker.current_frame, start * 2);
    assert_eq!(h.worker.tick_at_playhead(), beat_two);
}

fn audition_returns_to_source_after_an_overlapping_load(poll_while_pending: bool) {
    use crate::audition::{AuditionKey, ChangeEvaluation};

    let ws = compile("audition", HELD_PIECE);
    let edited = compile("audition", &HELD_PIECE.replace("c4:16", "d4:16"));
    let mut h = loaded(&ws);
    let (mut desk, _) = h.connect_desk(&ws);
    desk.set_strip_gain_db(0, -12.0, true);
    let key = AuditionKey {
        source_generation: desk.document.source_generation,
        ulids: vec![desk.edits.changes[0].record.ulid.clone()],
    };
    desk.edits.audition.requested = Some(key.clone());
    desk.install_audition(
        key,
        Ok(Box::new(ChangeEvaluation {
            workspace: edited.clone(),
            failures: Vec::new(),
        })),
    );
    let edit_seq = h.worker.requested_load_seq.load(Ordering::Acquire);
    h.worker
        .swap_prepared(Box::new(prepared(&h, &edited, edit_seq)));
    assert_eq!(h.worker.telemetry.loaded_seq(), edit_seq);
    assert_eq!(desk.audible_workspace().source.files, ws.source.files);

    desk.revert_change_card(0);
    assert!(desk.edits.changes.is_empty());
    desk.sync_audition();
    let source_seq = h.worker.requested_load_seq.load(Ordering::Acquire);
    assert!(source_seq > edit_seq);
    if poll_while_pending {
        assert!(desk.poll_audition_load());
        assert_eq!(desk.audible_workspace().source.files, edited.source.files);
        assert!(desk.edits.audition.has_pending_loads());
    }

    let mut failed = prepared(&h, &ws, source_seq);
    failed.executor = None;
    h.worker.swap_prepared(Box::new(failed));
    assert!(desk.poll_audition_load());
    assert!(!desk.edits.audition.has_pending_loads());
    assert_eq!(desk.audible_workspace().source.files, edited.source.files);
    assert_eq!(h.worker.telemetry.loaded_seq(), edit_seq);

    desk.edits.audition.requested = None;
    desk.sync_audition();
    let retry_seq = h.worker.requested_load_seq.load(Ordering::Acquire);
    h.worker
        .swap_prepared(Box::new(prepared(&h, &ws, retry_seq)));
    assert!(desk.poll_audition_load());
    assert_eq!(desk.audible_workspace().source.files, ws.source.files);
}

#[test]
fn audition_keeps_the_installed_edit_while_returning_to_source() {
    audition_returns_to_source_after_an_overlapping_load(true);
}

#[test]
fn audition_acknowledges_the_installed_edit_after_a_newer_load_fails() {
    audition_returns_to_source_after_an_overlapping_load(false);
}

fn wait_for_bounce(desk: &mut crate::DeskState) {
    use crate::state::BgJobKind;

    let deadline = Instant::now() + Duration::from_secs(5);
    while desk.active_bg_job_of_kind(&BgJobKind::Bounce).is_some() {
        desk.poll_background_jobs();
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn play_bounce_across_source_refresh(fail_load: bool) {
    use crate::state::{BounceScope, BounceStatus};

    let ws = compile("bounce-refresh", &gain_step_piece("probe", ""));
    let updated = compile(
        "bounce-refresh",
        &gain_step_piece("probe", "").replace("120bpm", "180bpm"),
    );
    let mut h = loaded(&ws);
    let (mut desk, commands) = h.connect_desk(&ws);
    let dir = tempfile::tempdir().unwrap();
    desk.set_bounce_cache_dir_for_test(dir.path().to_path_buf());
    let span = TickSpan {
        start: ScoreTick(CANONICAL_PPQ * 2),
        end: ScoreTick(CANONICAL_PPQ * 2 + CANONICAL_PPQ / 8),
    };
    desk.start_bounce(BounceScope::Loop(span));
    wait_for_bounce(&mut desk);
    h.drain_commands(&commands);
    let original = h.worker.cached_bounce.clone().unwrap();
    let id = desk.bounce_history[0].id;
    desk.return_to_live_playback();
    h.drain_commands(&commands);
    assert!(h.worker.cached_bounce.is_none());

    desk.apply_workspace_hot(updated.clone(), false, false, String::new());
    let seq = desk.loading_seq.unwrap();
    desk.play_bounce_record(id);
    let mut refresh = prepared(&h, &updated, seq);
    if fail_load {
        wait_for_bounce(&mut desk);
        h.drain_commands(&commands);
        assert_eq!(desk.loading_seq, Some(seq));
        assert_eq!(desk.active_bounce_record_id(), Some(id));
        assert_eq!(
            h.worker.cached_bounce.as_ref().unwrap().pcm(),
            original.pcm()
        );
        assert!(h.worker.playing);
        refresh.executor = None;
    } else {
        assert_eq!(desk.loading_bounce_record_id(), Some(id));
    }
    h.worker.swap_prepared(Box::new(refresh));
    desk.poll_background_jobs();
    wait_for_bounce(&mut desk);
    let mut sent_pcm = false;
    for command in commands.try_iter() {
        if let EngineCmd::SetCachedBounce(Some(bounce)) = &command {
            assert_eq!(bounce.pcm(), original.pcm());
            sent_pcm = true;
        }
        h.worker.handle_cmd(command);
    }
    assert!(sent_pcm);
    assert_eq!(desk.loading_seq, None);
    assert_eq!(desk.active_bounce_record_id(), Some(id));
    assert!(matches!(
        desk.bounce_history[0].status,
        BounceStatus::Ready(_)
    ));
    assert!(desk.transport.playing && h.worker.playing);
    assert_eq!(h.worker.current_frame, original.start_frame());
    assert_eq!(h.worker.loop_span, Some(span));
    assert!(h.worker.looping);
    assert_eq!(
        h.worker.cached_bounce.as_ref().unwrap().pcm(),
        original.pcm()
    );
    assert_eq!(take(&mut h, 64), original.pcm().0[..64]);
}

#[test]
fn render_history_plays_through_a_failed_source_refresh() {
    play_bounce_across_source_refresh(true);
}

#[test]
fn render_history_plays_through_a_successful_source_refresh() {
    play_bounce_across_source_refresh(false);
}

fn play_bounce_across_refreshed_audition(load_after_audition: bool) {
    use crate::state::BounceScope;

    let source = gain_step_piece("probe", "");
    let ws = compile("bounce-audition-refresh", &source);
    let updated = compile(
        "bounce-audition-refresh",
        &source.replace("120bpm", "180bpm"),
    );
    let mut h = loaded(&ws);
    let (mut desk, commands) = h.connect_desk(&ws);
    let dir = tempfile::tempdir().unwrap();
    desk.set_bounce_cache_dir_for_test(dir.path().to_path_buf());
    let start = ScoreTick(CANONICAL_PPQ * 2);
    desk.start_bounce(BounceScope::Loop(TickSpan {
        start,
        end: ScoreTick(start.0 + CANONICAL_PPQ / 8),
    }));
    wait_for_bounce(&mut desk);
    h.drain_commands(&commands);
    let original = h.worker.cached_bounce.clone().unwrap();
    let id = desk.active_bounce_record_id().unwrap();
    desk.return_to_live_playback();
    h.drain_commands(&commands);

    desk.set_strip_gain_db(0, -12.0, true);
    let staged = desk.edits.changes[0].record.ulid.clone();
    desk.apply_workspace_hot(updated.clone(), false, false, String::new());
    let refresh_seq = desk.loading_seq.unwrap();

    // Route the artifact completion separately to control its order relative to the audition.
    let normal_jobs = load_after_audition.then(|| std::mem::take(&mut desk.services.bg_jobs));
    desk.play_bounce_record(id);
    assert_eq!(desk.loading_bounce_record_id(), Some(id));
    let deferred = normal_jobs.map(|jobs| std::mem::replace(&mut desk.services.bg_jobs, jobs));
    if deferred.is_none() {
        wait_for_bounce(&mut desk);
        h.drain_commands(&commands);
        assert!(h.worker.playing);
        assert_eq!(take(&mut h, 64), original.pcm().0[..64]);
    }

    h.worker
        .swap_prepared(Box::new(prepared(&h, &updated, refresh_seq)));
    let deadline = Instant::now() + Duration::from_secs(5);
    let (seq, edited) = loop {
        desk.poll_background_jobs();
        let audition = h._loader.try_iter().find_map(|message| match message {
            LoaderMsg::Prepare { seq, ws, .. } if seq > refresh_seq => Some((seq, ws)),
            _ => None,
        });
        if let Some(audition) = audition {
            break audition;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(2));
    };
    h.drain_commands(&commands);
    let frame_before_audition = h.worker.current_frame;
    h.worker.swap_prepared(Box::new(prepared(&h, &edited, seq)));
    assert!(desk.poll_audition_load());
    assert_eq!(desk.document.workspace.source.files, updated.source.files);
    assert_eq!(desk.audible_workspace().source.files, edited.source.files);
    assert_ne!(edited.source.files, updated.source.files);
    assert!(desk.audition_failure(&staged).is_none());

    if let Some(deferred) = deferred {
        assert_eq!(desk.loading_bounce_record_id(), Some(id));
        desk.services.bg_jobs = deferred;
        wait_for_bounce(&mut desk);
    } else {
        assert_eq!(h.worker.current_frame, frame_before_audition);
    }
    h.drain_commands(&commands);
    assert_eq!(desk.active_bounce_record_id(), Some(id));
    assert!(desk.bounce_mix_stale);
    assert!(desk.transport.playing && h.worker.playing);
    assert_eq!(
        h.worker.cached_bounce.as_ref().unwrap().pcm(),
        original.pcm()
    );
    let offset = (h.worker.current_frame - original.start_frame()) as usize;
    assert_eq!(take(&mut h, 64), original.pcm().0[offset..offset + 64]);

    desk.return_to_live_playback();
    h.drain_commands(&commands);
    assert_eq!(desk.active_bounce_record_id(), None);
    assert!(h.worker.cached_bounce.is_none());
}

#[test]
fn render_history_load_completes_after_refreshed_audition_installs() {
    play_bounce_across_refreshed_audition(true);
}

#[test]
fn render_history_keeps_playing_when_refreshed_audition_installs() {
    play_bounce_across_refreshed_audition(false);
}

#[test]
fn three_recent_live_shortfalls_raise_the_bounce_suggestion() {
    let workspace = compile("underrun-probe", &gain_step_piece("probe", ""));
    let mut desk = crate::DeskState::from_compiled_workspace(
        workspace.clone(),
        None,
        None,
        true,
        String::new(),
    );
    let engine = EngineHandle::start(workspace, ScoreTick::ZERO, true, true, None).unwrap();
    let underruns = &engine.inner.telemetry.live_underruns;
    let now = Instant::now();
    desk.play();
    for seconds in [0, 3, 6] {
        underruns.record(now + Duration::from_secs(seconds));
    }
    assert!(!desk.update_bounce_prompt(&engine, now + Duration::from_secs(6), true));
    underruns.record(now + Duration::from_secs(7));
    assert!(desk.update_bounce_prompt(&engine, now + Duration::from_secs(7), true));
    assert!(desk.suggest_bounce_prompt);
    desk.dismiss_bounce_prompt();
    assert!(!desk.suggest_bounce_prompt);
    engine.shutdown();
}

/// Silent, and like a hosted plugin unable to save its state.
struct Unsaved(NodeId);
impl SnapshotBlob for Unsaved {
    fn snapshot_byte_len(&self) -> usize {
        0
    }
    fn write_snapshot(&self, _: u32, _: &mut [u8]) -> Result<usize, SnapshotError> {
        Err(SnapshotError::UnsupportedByKernel)
    }
    fn read_snapshot(&mut self, _: u32, _: &[u8]) -> Result<(), SnapshotError> {
        Err(SnapshotError::UnsupportedByKernel)
    }
}
impl AudioKernel for Unsaved {
    fn node_id(&self) -> NodeId {
        self.0
    }
    fn horizon(&self) -> RenderHorizon {
        RenderHorizon::OpaqueCachedStem { input_digest: 0 }
    }
    fn reset(&mut self, _: u32) {}
    fn process(
        &mut self,
        _: TransportSlice,
        _: &[GestureEvent],
        _: &mut AudioBlock<'_>,
    ) -> ProcessStatus {
        ProcessStatus::SOUNDING
    }
}

#[test]
fn freezing_a_plugin_strip_lets_seeks_restore_checkpoints() {
    let ws = compile("freeze-seek", &gain_step_piece("probe", ""));
    let mut h = loaded(&ws);
    h.worker.live.interval = ENGINE_BLOCK_FRAMES as u64 * 64;
    let node = instrument_of(&h, "ta");
    let exec = h.worker.executor.as_mut().unwrap();
    let _ = exec.replace_kernel(node, Box::new(Unsaved(node)));
    h.worker.handle_cmd(EngineCmd::Play);
    take(&mut h, 40_000);
    assert_eq!(h.worker.live.checkpoint_frames().count(), 0);

    let pcm = vec![0.125; 96_000];
    h.worker.handle_cmd(EngineCmd::SetFrozenInput(
        *ws.topology.tracks[0].insert_nodes.last().unwrap(),
        Some(FrozenInput {
            pcm: Arc::new((pcm.clone(), pcm)),
            captured: Arc::new([node].into()),
        }),
    ));
    h.worker.handle_cmd(EngineCmd::SeekTick(ScoreTick(0)));
    let continuous = take(&mut h, 60_000);
    let tick = ScoreTick(CANONICAL_PPQ * 2);
    h.worker.handle_cmd(EngineCmd::SeekTick(tick));
    let at = h.worker.current_frame as usize;
    let resumed = take(&mut h, 4_000);
    assert!(h.worker.live.last_start > Some(0), "restored, not replayed");
    assert_eq!(resumed[..], continuous[at..at + 4_000]);
}

#[test]
fn installing_a_frozen_input_keeps_live_transport_advancing() {
    let workspace = compile("freeze-block", &gain_step_piece("probe", ""));
    let mut h = loaded(&workspace);
    h.worker.handle_cmd(EngineCmd::Play);
    h.worker.render_one_block();
    while h.consumer.pop().is_ok() {}
    let frame = h.worker.current_frame;
    let track = &workspace.topology.tracks[0];
    let fader = *track.insert_nodes.last().unwrap();
    let pcm = vec![0.125; 4096];
    h.worker.handle_cmd(EngineCmd::SetFrozenInput(
        fader,
        Some(FrozenInput {
            pcm: Arc::new((pcm.clone(), pcm)),
            captured: Arc::new(track.instrument_node.into_iter().collect()),
        }),
    ));
    assert!(h.worker.playing);
    assert_eq!(h.worker.current_frame, frame);
    h.worker.render_one_block();
    assert_eq!(h.worker.current_frame, frame + ENGINE_BLOCK_FRAMES as u64);
    assert_eq!(h.consumer.pop().unwrap().samples, [0.125; 2]);

    h.retired_frozen
        .pop()
        .unwrap_or_else(|_| panic!("initial slots"))
        .release();
    let slots_ptr = h.worker.frozen_inputs.as_ptr();
    let replacement = Arc::new((vec![0.25; 4096], vec![0.25; 4096]));
    h.worker.handle_cmd(EngineCmd::SetFrozenInput(
        fader,
        Some(FrozenInput {
            pcm: replacement.clone(),
            captured: Arc::new(BTreeSet::new()),
        }),
    ));
    assert_eq!(h.worker.frozen_inputs.as_ptr(), slots_ptr);
    assert!(matches!(
        h.retired_frozen.pop(),
        Ok(RetiredFrozen::Input(_))
    ));

    let slots = frozen_input_slots(&h.worker.topo);
    let submitted_ptr = slots.as_ptr();
    h.worker.handle_cmd(EngineCmd::SetFrozenInputs(slots));
    assert_eq!(h.worker.frozen_inputs.as_ptr(), submitted_ptr);
    let Ok(RetiredFrozen::Slots(retired)) = h.retired_frozen.pop() else {
        panic!("previous slot vector was not sent to the reaper");
    };
    assert!(Arc::ptr_eq(
        &retired[fader.0 as usize].as_ref().unwrap().pcm,
        &replacement
    ));
    assert!(h.worker.frozen_inputs[fader.0 as usize].is_none());
}

#[test]
fn comparison_credits_consumed_audio_and_replays_a_short_span_from_its_origin() {
    let ws = compile("pair", HELD_PIECE);
    let mut h = loaded(&ws);
    let rate = h.worker.sample_rate;
    let tone: Vec<_> = (0..rate / 2)
        .map(|i| 0.2 * (i as f32 * 220.0 * std::f32::consts::TAU / rate as f32).cos())
        .collect();
    let clip = BounceClip::from_planar("one", &tone, &tone, rate);
    h.worker.handle_cmd(EngineCmd::LoadAbxClips {
        clips: MatchedPair::new([clip.clone(), clip]).unwrap(),
        generation: 17,
        offset_secs: 0.375,
        enabled: true,
        hidden_x_is_b: false.into(),
    });
    h.worker.handle_cmd(EngineCmd::SetLooping(false));
    h.worker.handle_cmd(EngineCmd::Play);
    h.worker.render_one_block();
    assert_eq!(h.worker.telemetry.heard.load(Ordering::Relaxed), 0);
    let first = h.consumer.pop().unwrap();
    let mut heard = 0;
    first.write_to(&mut [0.0; 2], &mut heard);
    assert_eq!(heard, (17 << 3) | 1);
    while h.consumer.pop().is_ok() {}
    h.worker.handle_cmd(EngineCmd::SwitchAbx(AbxSide::B));
    let mut credited = 0;
    for _ in 0..rate as usize / ENGINE_BLOCK_FRAMES {
        if !h.worker.playing {
            break;
        }
        h.worker.render_one_block();
        while let Ok(frame) = h.consumer.pop() {
            frame.write_to(&mut [0.0; 2], &mut heard);
            if matches!(OutputSource::decode(frame.source), OutputSource::Trial(..)) {
                credited += 1;
            }
        }
    }
    assert!(credited > 0);
    assert_eq!(heard, (17 << 3) | 3);
    assert!(!h.worker.playing);
    h.worker.handle_cmd(EngineCmd::Play);
    h.worker.render_one_block();
    assert_eq!(first.samples, h.consumer.pop().unwrap().samples);
    assert_eq!(
        h.worker.current_frame,
        (0.375 * rate as f64).round() as u64 + ENGINE_BLOCK_FRAMES as u64
    );
}

#[test]
fn output_follows_consumption_even_when_the_worker_changes_seek_policy_ahead_of_it() {
    let workspace = compile("device-tags", &gain_step_piece("probe", ""));
    let mut h = loaded(&workspace);
    let (desk, _) = h.connect_desk(&workspace);
    let engine = desk.services.engine.as_ref().unwrap();
    h.worker
        .handle_cmd(EngineCmd::SetSeekMode(SeekMode::PreRoll));
    h.worker.handle_cmd(EngineCmd::Play);
    h.worker.render_one_block();
    h.worker.handle_cmd(EngineCmd::SetSeekMode(SeekMode::Exact));
    h.worker.render_one_block();
    let mut out = [0.; 2 * ENGINE_BLOCK_FRAMES];
    assert_eq!(engine.last_output(), OutputSource::Idle);
    for expected in [
        OutputSource::Live(1, SeekMode::PreRoll),
        OutputSource::Live(1, SeekMode::Exact),
        OutputSource::Idle,
    ] {
        h.worker
            .telemetry
            .write_device::<true>(&mut h.consumer, &mut out, 2);
        assert_eq!(engine.last_output(), expected);
        assert_eq!(engine.heard(), 0);
    }
}

#[test]
fn recovered_store_and_embedded_edits_match_the_live_ring_and_applied_source() {
    use crate::{DeskState, audition::evaluate_changes};
    use muz_workspace::CollaborationStore;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("piece.mz");
    let source = HELD_PIECE.replacen("@ -6.0dB", "@ -6.0dB, pan = 0.3", 1);
    std::fs::write(&path, &source).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
    let identity = || {
        let meta = path.metadata().unwrap();
        (meta.uid(), meta.gid(), meta.mode())
    };
    let initial = identity();
    let edit = {
        let mut desk = DeskState::load_project_dir(&path, true);
        desk.set_strip_gain_db(0, -15., true);
        desk.edits.changes[0].record.clone()
    };
    let origin = compile_target(&path).unwrap();
    let embedded = evaluate_changes(&origin, std::slice::from_ref(&edit), None).unwrap();
    assert!(embedded.failures.is_empty(), "{:?}", embedded.failures);
    let preview =
        evaluate_changes(&origin, std::slice::from_ref(&edit), Some(temp.path())).unwrap();
    assert!(preview.failures.is_empty(), "{:?}", preview.failures);
    let mut desk = DeskState::load_project_dir(&path, true);
    assert_eq!(desk.edits.changes[0].record, edit);
    desk.sync_audition();
    let until = Instant::now() + Duration::from_secs(10);
    while desk.edits.audition.is_settling() {
        desk.poll_background_jobs();
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(2));
    }
    let pending = desk.audible_workspace();
    assert_eq!(pending.topology, preview.workspace.topology);
    assert_eq!(pending.topology, embedded.workspace.topology);
    assert_eq!(pending.topology.tracks[0].send_gain_db, -15.);
    let span = TickSpan {
        start: ScoreTick(0),
        end: ScoreTick(muz_types::CANONICAL_PPQ),
    };
    let offline = |ws: &CompiledWorkspace| {
        render_workspace_span_clip("pending", ws, span, DEFAULT_SAMPLE_RATE)
            .unwrap()
            .frames
    };
    let reference = offline(&preview.workspace);
    assert!(reference.iter().any(|[l, r]| (l - r).abs() > 0.001));
    let compare = |pcm: &[[f32; 2]]| {
        assert_eq!(reference.len(), pcm.len());
        if let Some(frame) = reference.iter().zip(pcm).position(|(a, b)| a != b) {
            panic!(
                "different stereo frame {frame}: {:?} vs {:?}",
                reference[frame], pcm[frame]
            );
        }
    };
    compare(&offline(&embedded.workspace));
    let mut h = loaded(pending);
    h.worker.handle_cmd(EngineCmd::Play);
    let mut live = Vec::new();
    for _ in 0..reference.len().div_ceil(ENGINE_BLOCK_FRAMES) + 8 {
        h.worker.render_one_block();
        while let Ok(frame) = h.consumer.pop() {
            live.push(frame.samples);
        }
        if live.len() >= reference.len() {
            break;
        }
    }
    live.truncate(reference.len());
    compare(&live);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
    drop(desk);
    let link = temp.path().join("other-link");
    std::fs::hard_link(&path, &link).unwrap();
    let store = CollaborationStore::open(temp.path()).unwrap();
    let error = store.apply_staged_change(&edit.ulid, 1, None).unwrap_err();
    assert!(matches!(
        error.downcast_ref::<muz_workspace::store::StoreError>(),
        Some(muz_workspace::store::StoreError::HardLinked { .. })
    ));
    assert_eq!(store.revision().unwrap(), 0);
    assert_eq!(std::fs::read_to_string(&link).unwrap(), source);
    drop(store);
    std::fs::remove_file(link).unwrap();
    let mut reopened = DeskState::load_project_dir(&path, true);
    reopened.apply_change_card(0).unwrap();
    assert_eq!(identity(), initial);
    let applied = compile_target(&path).unwrap();
    compare(&offline(&applied));
    let store = CollaborationStore::open(temp.path()).unwrap();
    assert_eq!(store.revision().unwrap(), 1);
    assert_eq!(store.load_change(&edit.ulid).unwrap(), edit);
    assert!(store.list_changes().unwrap().is_empty());
}

#[test]
fn X_desk_periods_count_only_requested_frames_not_delivered_by_the_sink() {
    let mut h = loaded(&compile("desk_shortages", HELD_PIECE));
    let tel = h.worker.telemetry.clone();
    let cursors = h.worker.cursors.clone();
    let mut period = [0.; ENGINE_BLOCK_FRAMES * 4];
    let mut callback = |frames: usize| {
        period.fill(f32::NAN);
        tel.sink_period::<true>(&mut h.consumer, &cursors, &mut period[..frames * 2], 2);
        assert!(period[..frames * 2].iter().all(|v| v.is_finite()));
    };
    callback(ENGINE_BLOCK_FRAMES);
    h.worker.handle_cmd(EngineCmd::Play);
    callback(ENGINE_BLOCK_FRAMES);
    assert_eq!(cursors.shortages(), Some((0, 0)), "unprimed startup");

    h.worker.render_one_block();
    let n = ENGINE_BLOCK_FRAMES as u64;
    callback(ENGINE_BLOCK_FRAMES * 2);
    assert_eq!(cursors.shortages(), Some((1, n)));
    assert_eq!(tel.live_underruns.cursor.load(Ordering::Relaxed), 1);
    h.worker.publish_snapshot(0);
    let snap = tel.read();
    assert_eq!((snap.underrun_count, snap.missing_frames), (1, n));
    callback(ENGINE_BLOCK_FRAMES);
    assert_eq!(cursors.shortages(), Some((2, n * 2)));
    h.worker.render_one_block();
    callback(ENGINE_BLOCK_FRAMES);
    assert_eq!(cursors.shortages(), Some((2, n * 2)));
    // Every requested frame was delivered, even though its samples were silent.
    for _ in 0..n {
        assert!(
            h.worker
                .producer
                .push(OutputFrame {
                    samples: [0., 0.],
                    source: 0
                })
                .is_ok()
        );
    }
    cursors.commit_write(n);
    callback(ENGINE_BLOCK_FRAMES);
    assert_eq!(cursors.shortages(), Some((2, n * 2)));
    callback(ENGINE_BLOCK_FRAMES);
    assert!(tel.live_underruns.has_recent(Instant::now(), None));
    h.worker.handle_cmd(EngineCmd::Pause);
    callback(ENGINE_BLOCK_FRAMES);
    assert_eq!(cursors.shortages(), Some((3, n * 3)));
    let snap = tel.read();
    assert_eq!((snap.underrun_count, snap.missing_frames), (3, n * 3));
}

/// A flood that lasts has one row, whose count goes up, and leaves the error
/// queue to other failures.
#[test]
fn a_lasting_flood_keeps_one_diagnostic() {
    let ws = compile("desk_live_flood", HELD_PIECE);
    let h = loaded(&ws);
    let (mut desk, _commands) = h.connect_desk(&ws);
    let telemetry = h.worker.telemetry.clone();
    while telemetry.take_error().is_some() {}
    let rows = |desk: &crate::DeskState| -> Vec<String> {
        let rows = desk.bg_job_errors.iter();
        rows.map(|row| row.message.clone()).collect()
    };
    for second in 0..30 {
        telemetry.note_lost_events(vec![("lead.synth".into(), 10 + second)]);
        if second % 3 == 0 {
            desk.poll_background_jobs();
            assert_eq!(rows(&desk).len(), 1);
        }
    }
    telemetry.report("device unplugged".into());
    desk.poll_background_jobs();
    let shown = rows(&desk);
    assert_eq!(shown.len(), 2, "{shown:?}");
    assert!(shown[0].contains("`lead.synth`") && shown[0].contains("735 of them"));
    assert_eq!(shown[1], "device unplugged");

    // Dismissed, it stays away until losses stop and start again.
    desk.dismiss_bg_job_error(0);
    telemetry.note_lost_events(vec![("lead.synth".into(), 5)]);
    desk.poll_background_jobs();
    assert_eq!(rows(&desk), ["device unplugged"]);
    telemetry.note_lost_events(Vec::new());
    desk.poll_background_jobs();
    for _ in 0..2 {
        telemetry.note_lost_events(vec![("lead.synth".into(), 3)]);
        telemetry.note_lost_events(Vec::new());
        desk.poll_background_jobs();
        let shown = rows(&desk);
        assert_eq!(shown.len(), 2, "{shown:?}");
        assert!(shown[1].contains("3 of them"), "{shown:?}");
    }

    // A new worker's first spell is news, whatever the last worker's number was.
    desk.dismiss_bg_job_error(1);
    telemetry.lost_events.lock().unwrap().clear();
    desk.poll_background_jobs();
    for _ in 0..3 {
        telemetry.note_lost_events(Vec::new());
        telemetry.note_lost_events(vec![("lead.synth".into(), 4)]);
    }
    desk.poll_background_jobs();
    assert_eq!(rows(&desk).len(), 2);
}
