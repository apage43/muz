use super::provenance::provenance_index;
use super::*;
use crate::audio_cache::CachedAudio;
use muz_render::RenderScope;
use muz_render::testing::FakePlugin;
use muz_render::{PrepareOptions, PreparedRender};
use muz_score::{CompileSession, compile_target};
use muz_types::AudioEdge;

const PIECE: &str = r#"piece probe
meter 4/4
tempo 120bpm
form main:2
tail 0.1s
part lead in main : Mono {
  score {
    | c4:w |
    | e4:w |
  }
}
part pad in main : Mono {
  score {
    | c3:w |
    | e3:w |
  }
}
track lead = lead -> synth.studio() -> band @ -6dB
track pad = pad -> synth.studio() -> band @ -9dB
bus band = [] -> master @ -3dB
check lead: range(C3..C6)
check master: true_peak(< 0.0dBTP)
"#;

struct Piece {
    dir: tempfile::TempDir,
    target: PathBuf,
}

impl Piece {
    fn new(source: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("piece.mz");
        std::fs::write(&target, source).unwrap();
        Self { dir, target }
    }

    fn open(&self) -> DeskState {
        let workspace = compile_target(&self.target).unwrap();
        let mut desk = DeskState::from_compiled_workspace(
            workspace,
            Some(self.dir.path().to_path_buf()),
            Some(self.target.clone()),
            true,
            String::new(),
        );
        desk.audio_backend.bounce_cache_dir = Some(self.dir.path().join("cache/mz/bounces"));
        desk
    }
}

fn wait_for_job(desk: &mut DeskState, kind: BgJobKind) {
    let until = Instant::now() + Duration::from_secs(20);
    while desk.bg_jobs.values().any(|job| job.kind == kind) {
        desk.poll_background_jobs();
        assert!(Instant::now() < until, "{kind:?}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn wait_for_piece(desk: &mut DeskState) {
    let until = Instant::now() + Duration::from_secs(5);
    while desk.is_piece_loading() {
        desk.poll_background_jobs();
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn reload(desk: &mut DeskState, piece: &Piece) {
    desk.apply_workspace_hot(
        compile_target(&piece.target).unwrap(),
        false,
        false,
        String::new(),
    );
}

fn strip(desk: &DeskState, name: &str) -> usize {
    desk.strips
        .iter()
        .position(|strip| strip.id == name)
        .unwrap()
}

#[test]
fn gates_evaluate_score_and_audio_and_drop_an_old_generation() {
    let piece = Piece::new(&format!(
        "{PIECE}check master: true_peak(< -90dBTP, scope = section)\n"
    ));
    let mut desk = piece.open();
    desk.run_gates();
    wait_for_job(&mut desk, BgJobKind::Gates);
    let report = desk.gates_report.clone().unwrap();
    assert_eq!(report.passed, 2);
    assert_eq!(report.failed, 1);
    assert_eq!(report.warnings, 0);
    let peak = report
        .metrics
        .iter()
        .find(|row| row.id == "true_peak" && row.section.is_none())
        .unwrap();
    assert!(peak.measured.ends_with(" dBTP"));
    assert_eq!(peak.source_line, Some(22));
    let failure = &report.metrics[0];
    assert_eq!(failure.status, muz_types::GateStatus::Failed);
    assert_eq!(failure.section.as_deref(), Some("main#1"));
    assert_eq!(failure.source_line, Some(23));
    let range = report.metrics.iter().find(|row| row.id == "range").unwrap();
    assert_eq!(range.track_id.as_deref(), Some("lead"));

    desk.run_gates();
    let stamp = desk.bg_jobs.values().next().unwrap().stamp.clone();
    reload(&mut desk, &piece);
    desk.services
        .bg_jobs
        .sender()
        .send(BgCompletion::GatesDone {
            job: stamp,
            result: Ok(DeskGatesReport {
                passed: 0,
                ..report.clone()
            }),
        })
        .unwrap();
    desk.poll_background_jobs();
    assert_eq!(desk.gates_report, Some(report));
    assert!(desk.gates_stale);
}

#[test]
fn frozen_track_persists_validates_and_goes_stale_after_source_change() {
    let piece = Piece::new(PIECE);
    let mut desk = piece.open();
    desk.start_freeze_track("lead".into()).unwrap();
    wait_for_job(&mut desk, BgJobKind::Freeze("lead".into()));
    assert_eq!(
        desk.freeze_status_for("lead"),
        FreezeStatus::Frozen,
        "{:?}",
        desk.bg_job_errors
    );
    let path = desk.freeze_path("lead").unwrap();
    assert!(path.is_file());
    let before = std::fs::read(&path).unwrap();
    let pcm = desk.frozen_strips["lead"].input.pcm.clone();
    let mut reopened = piece.open();
    assert_eq!(reopened.freeze_status_for("lead"), FreezeStatus::Queued);
    assert!(reopened.frozen_strips.is_empty());
    wait_for_job(&mut reopened, BgJobKind::Freeze("lead".into()));
    assert_eq!(reopened.freeze_status_for("lead"), FreezeStatus::Frozen);
    assert!(reopened.bg_jobs.is_empty());
    assert_eq!(&*reopened.frozen_strips["lead"].input.pcm, &*pcm);
    assert_eq!(std::fs::read(&path).unwrap(), before);

    let mut damaged = piece.open();
    let pcm_path = std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .find_map(|item| {
            let path = item.unwrap().path();
            (path.extension().and_then(|extension| extension.to_str()) == Some("wav"))
                .then_some(path)
        })
        .unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(pcm_path)
        .unwrap()
        .set_len(68)
        .unwrap();
    reload(&mut damaged, &piece);
    wait_for_job(&mut damaged, BgJobKind::Freeze("lead".into()));
    assert_eq!(damaged.freeze_status_for("lead"), FreezeStatus::OutOfDate);
    assert!(damaged.frozen_strips.is_empty());

    std::fs::write(&piece.target, PIECE.replace("e4:w", "f4:w")).unwrap();
    reload(&mut reopened, &piece);
    wait_for_job(&mut reopened, BgJobKind::Freeze("lead".into()));
    assert_eq!(reopened.freeze_status_for("lead"), FreezeStatus::OutOfDate);
    assert!(reopened.frozen_strips.is_empty());
}

fn master(desk: &DeskState, freeze: bool) -> Vec<f32> {
    let mut prep = PreparedRender::prepare(
        &desk.document.workspace,
        desk.document.topology.clone(),
        &PrepareOptions::default(),
    )
    .unwrap();
    if freeze {
        for (id, input) in desk.frozen_inputs() {
            prep.executor
                .set_frozen_input(id, input.pcm, input.captured);
        }
    }
    let mix = compute_live_mix_state(&desk.document.topology, &desk.strips);
    prep.executor.set_render_mix(mix.overrides, mix.muted_edges);
    prep.render(&RenderRequest {
        scope: RenderScope::Span {
            frames: 48_000..49_024,
            mode: SectionMode::Exact,
        },
        ..RenderRequest::full().checkpoints(muz_render::Checkpoints::Off)
    })
    .unwrap()
    .master
    .0
}

#[test]
fn bus_freeze_matches_its_cut_and_keeps_fader_and_mute_live() {
    let piece = Piece::new(PIECE);
    let mut desk = piece.open();
    let target = FreezeTarget::Bus("band".into());
    assert_eq!(
        desk.freeze_eligibility(target.clone()).unwrap(),
        ["lead", "pad"]
    );
    let live = master(&desk, false);
    assert!(live.iter().any(|sample| sample.abs() > 0.001));
    desk.start_freeze(target).unwrap();
    wait_for_job(&mut desk, BgJobKind::Freeze("band".into()));
    assert_eq!(
        desk.freeze_status_for("band"),
        FreezeStatus::Frozen,
        "{:?}",
        desk.bg_job_errors
    );
    let frozen = master(&desk, true);
    assert_eq!(frozen.len(), live.len());
    assert!(
        frozen
            .iter()
            .zip(&live)
            .all(|(frozen, live)| (frozen - live).abs() < 1e-6)
    );

    let band = strip(&desk, "band");
    desk.set_strip_gain_db(band, -9.0, false);
    assert_eq!(desk.freeze_status_for("band"), FreezeStatus::Frozen);
    let quieter = master(&desk, true);
    assert!(
        quieter
            .iter()
            .zip(&live)
            .all(|(quiet, full)| (quiet - full * 10_f32.powf(-6.0 / 20.0)).abs() < 1e-6)
    );
    desk.toggle_mute(band);
    assert_eq!(desk.freeze_status_for("band"), FreezeStatus::Frozen);
    assert!(master(&desk, true).iter().all(|sample| sample.abs() < 1e-7));

    let lead = strip(&desk, "lead");
    let gain = desk.strips[lead].gain_db;
    assert_eq!(desk.frozen_bus_capturing_strip("lead"), Some("band"));
    desk.set_strip_gain_db(lead, gain + 1.0, false);
    assert_eq!(desk.strips[lead].gain_db, gain);
    desk.unfreeze_and_apply_upstream_edit("lead", |desk| {
        desk.set_strip_gain_db(lead, gain + 1.0, false)
    })
    .unwrap();
    assert_eq!(desk.freeze_status_for("band"), FreezeStatus::Live);
    assert_eq!(desk.strips[lead].gain_db, gain + 1.0);
    assert!(!desk.freeze_path("band").unwrap().exists());
}

#[test]
fn soloed_bus_freeze_preserves_its_inputs_alongside_an_unrelated_solo() {
    let piece = Piece::new(&PIECE.replace(
        "track pad = pad -> synth.studio() -> band",
        "track pad = pad -> synth.studio() -> master",
    ));
    let mut desk = piece.open();
    desk.toggle_solo(strip(&desk, "band"));
    desk.toggle_solo(strip(&desk, "pad"));
    let live = master(&desk, false);
    desk.start_freeze(FreezeTarget::Bus("band".into())).unwrap();
    wait_for_job(&mut desk, BgJobKind::Freeze("band".into()));
    let stem = &desk.frozen_strips["band"].input.pcm;
    assert!(stem.0.iter().any(|sample| sample.abs() > 0.001));
    assert_eq!(master(&desk, true), live);
}

#[test]
fn replacing_an_impulse_response_invalidates_both_audio_caches() {
    let piece = Piece::new(&PIECE.replace(
        "track lead = lead -> synth.studio()",
        "track lead = lead -> synth.studio() -> [fx.convolution(\"room.wav\")]",
    ));
    let ir = piece.dir.path().join("room.wav");
    let write_ir = |size, amplitude| {
        let mut impulse = vec![0.0; size];
        impulse[0] = amplitude;
        muz_kernels::write_wav_stereo(&ir, DEFAULT_SAMPLE_RATE, &impulse, &impulse).unwrap();
    };
    write_ir(64, 0.5);
    let mut first = piece.open();
    first.start_freeze_track("lead".into()).unwrap();
    wait_for_job(&mut first, BgJobKind::Freeze("lead".into()));
    assert_eq!(first.freeze_status_for("lead"), FreezeStatus::Frozen);
    first.start_bounce(BounceScope::WholePiece);
    wait_for_job(&mut first, BgJobKind::Bounce);
    let original = first.bounce_history[0].status.clone();
    assert!(matches!(original, BounceStatus::Ready(_)));

    write_ir(96, 0.25);
    let mut reopened = piece.open();
    wait_for_job(&mut reopened, BgJobKind::Freeze("lead".into()));
    assert_eq!(reopened.freeze_status_for("lead"), FreezeStatus::OutOfDate);
    reopened.start_bounce(BounceScope::WholePiece);
    wait_for_job(&mut reopened, BgJobKind::Bounce);
    let record = &reopened.bounce_history[0];
    assert!(matches!(record.status, BounceStatus::Ready(_)));
    assert_ne!(record.status, original);
    assert!(!record.cached_hit);
}

#[test]
fn auditioned_score_edits_feed_bounce_and_freeze() {
    let piece = Piece::new(PIECE);
    let mut desk = piece.open();
    desk.start_bounce(BounceScope::WholePiece);
    wait_for_job(&mut desk, BgJobKind::Bounce);
    let original = desk.bounce_history[0].status.clone();
    let original_bounce = desk
        .audio_backend
        .bounce
        .as_ref()
        .unwrap()
        .playback
        .pcm()
        .clone();
    desk.start_freeze_track("lead".into()).unwrap();
    wait_for_job(&mut desk, BgJobKind::Freeze("lead".into()));
    let original_stem = desk.frozen_strips["lead"].input.pcm.clone();

    let id = desk.sketch.notes[0].id;
    desk.sketch.delete_note(id).unwrap();
    desk.stage_sketch_override().unwrap();
    desk.sync_audition();
    let until = Instant::now() + Duration::from_secs(5);
    while desk.edits.audition.is_settling() {
        desk.poll_background_jobs();
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_ne!(
        desk.audible_workspace().source.files,
        desk.document.workspace.source.files
    );
    assert_eq!(
        desk.audible_workspace().source.root_dir,
        desk.document.workspace.source.root_dir
    );
    wait_for_job(&mut desk, BgJobKind::Freeze("lead".into()));
    assert_eq!(desk.freeze_status_for("lead"), FreezeStatus::OutOfDate);
    desk.start_freeze_track("lead".into()).unwrap();
    wait_for_job(&mut desk, BgJobKind::Freeze("lead".into()));
    assert_ne!(desk.frozen_strips["lead"].input.pcm, original_stem);

    desk.start_bounce(BounceScope::WholePiece);
    wait_for_job(&mut desk, BgJobKind::Bounce);
    assert!(matches!(
        desk.bounce_history[0].status,
        BounceStatus::Ready(_)
    ));
    assert_ne!(desk.bounce_history[0].status, original);
    let edited_bounce = desk.audio_backend.bounce.as_ref().unwrap().playback.pcm();
    assert_ne!(edited_bounce, &original_bounce);
}

#[test]
fn playing_an_older_bounce_uses_its_exact_pcm_and_arms_loop_records() {
    let piece = Piece::new(PIECE);
    let mut desk = piece.open();
    desk.start_bounce(BounceScope::WholePiece);
    wait_for_job(&mut desk, BgJobKind::Bounce);
    let older = desk.bounce_history[0].id;
    let stamp = desk.active_bounce_stamp().unwrap();
    desk.document.revision += 1;
    let older_pcm = desk
        .audio_backend
        .bounce
        .as_ref()
        .unwrap()
        .playback
        .pcm()
        .clone();
    desk.toggle_mute(strip(&desk, "lead"));
    desk.start_bounce(BounceScope::WholePiece);
    wait_for_job(&mut desk, BgJobKind::Bounce);
    assert_ne!(
        desk.audio_backend.bounce.as_ref().unwrap().playback.pcm(),
        &older_pcm
    );
    desk.play_bounce_record(older);
    assert!(!desk.transport.playing);
    wait_for_job(&mut desk, BgJobKind::Bounce);
    let active = desk.audio_backend.bounce.as_ref().unwrap();
    assert_eq!(desk.active_bounce_stamp(), Some(stamp));
    assert_ne!(stamp.revision, desk.document.revision);
    assert_eq!(active.playback.record_id, older);
    assert_eq!(active.playback.pcm(), &older_pcm);
    assert_eq!(desk.bounce_history.len(), 2);
    assert!(desk.transport.playing);

    desk.pause();
    let span = TickSpan {
        start: ScoreTick(CANONICAL_PPQ * 4),
        end: ScoreTick(CANONICAL_PPQ * 8),
    };
    desk.start_bounce(BounceScope::Loop(span));
    wait_for_job(&mut desk, BgJobKind::Bounce);
    let loop_id = desk.bounce_history[0].id;
    desk.return_to_live_playback();
    desk.seek_to_tick(ScoreTick::ZERO);
    desk.play_bounce_record(loop_id);
    wait_for_job(&mut desk, BgJobKind::Bounce);
    assert!(desk.transport.playing);
    assert!(desk.transport.looping);
    assert_eq!(desk.transport.loop_span, Some(span));
    assert_eq!(desk.playhead_tick(), span.start);
    assert_eq!(
        desk.audio_backend
            .bounce
            .as_ref()
            .unwrap()
            .playback
            .record_id,
        loop_id
    );

    let loop_start_frame = desk.telemetry.current_frame;
    let other = Piece::new(&PIECE.replace("120bpm", "180bpm"));
    desk.open_piece_path_sync(&other.target);
    wait_for_piece(&mut desk);
    desk.play_bounce_record(loop_id);
    wait_for_job(&mut desk, BgJobKind::Bounce);
    assert_eq!(desk.playhead_tick(), span.start);
    assert_eq!(desk.telemetry.current_frame, loop_start_frame);
    assert_eq!(
        desk.audio_backend
            .bounce
            .as_ref()
            .unwrap()
            .playback
            .record_id,
        loop_id
    );
    desk.shutdown();
}

#[test]
fn a_failed_sketch_write_leaves_the_draft_dirty_across_switches() {
    let piece = Piece::new(PIECE);
    let other = Piece::new(&PIECE.replace("piece probe", "piece other"));
    let mut desk = piece.open();
    let id = desk.sketch.notes[0].id;
    desk.sketch.delete_note(id).unwrap();
    let notes = desk.sketch.notes.clone();
    std::fs::remove_dir_all(piece.dir.path().join(".muzdesk")).ok();
    std::fs::write(piece.dir.path().join(".muzdesk"), "").unwrap();
    desk.stage_sketch_override().unwrap();
    assert!(desk.is_sketch_dirty());
    assert!(desk.edits.changes.is_empty());
    assert!(
        desk.error_banner
            .as_deref()
            .is_some_and(|message| message.contains("Save edit failed"))
    );
    desk.open_piece_path_sync(&other.target);
    wait_for_piece(&mut desk);
    desk.open_piece_path_sync(&piece.target);
    wait_for_piece(&mut desk);
    assert!(desk.is_sketch_dirty());
    assert_eq!(desk.sketch.notes, notes);
    desk.shutdown();
}

#[test]
fn an_engine_load_failure_keeps_the_previous_target_and_frozen_mix() {
    let piece = Piece::new(PIECE);
    let broken = piece.dir.path().join("broken.mz");
    std::fs::write(
        &broken,
        PIECE.replace("synth.studio()", "sampler.sfz(\"absent.sfz\")"),
    )
    .unwrap();
    let mut desk = piece.open();
    desk.start_runtime(None, false);
    wait_for_piece(&mut desk);
    let engine = desk.services.engine.clone().unwrap();
    let installed_seq = engine.loaded_seq();
    desk.start_freeze_track("lead".into()).unwrap();
    wait_for_job(&mut desk, BgJobKind::Freeze("lead".into()));
    let pcm = desk.frozen_strips["lead"].input.pcm.clone();
    desk.set_strip_gain_db(strip(&desk, "lead"), -13.0, false);
    desk.play();
    desk.open_piece_path(&broken);
    assert_eq!(
        desk.document.compile_target_path.as_ref(),
        Some(&piece.target)
    );
    wait_for_piece(&mut desk);
    assert_eq!(
        desk.document.compile_target_path.as_ref(),
        Some(&piece.target)
    );
    assert_eq!(engine.loaded_seq(), installed_seq);
    assert_eq!(desk.strips[strip(&desk, "lead")].gain_db, -13.0);
    assert!(Arc::ptr_eq(&desk.frozen_strips["lead"].input.pcm, &pcm));
    assert!(desk.transport.playing);
    assert!(
        desk.bg_job_errors
            .iter()
            .any(|err| err.kind == BgJobKind::Engine)
    );
    desk.shutdown();
}

#[test]
fn sketch_stage_acknowledges_only_the_submitted_edit_version() {
    let piece = Piece::new(PIECE);
    let mut desk = piece.open();
    desk.rebuild_desk_worker(true);
    let id = desk.sketch.notes[0].id;
    desk.sketch.set_velocity(id, 0.25).unwrap();
    desk.stage_sketch_override().unwrap();
    assert!(desk.is_sketch_dirty());
    desk.sketch.set_velocity(id, 0.5).unwrap();
    assert!(desk.wait_for_desk_worker(Duration::from_secs(5)));
    assert_eq!(desk.edits.changes.len(), 1);
    assert!(desk.is_sketch_dirty());
    assert_eq!(
        desk.sketch_drafts.values().next().unwrap().notes,
        desk.sketch.notes
    );

    desk.stage_sketch_override().unwrap();
    assert!(desk.wait_for_desk_worker(Duration::from_secs(5)));
    assert!(!desk.is_sketch_dirty());
    assert!(desk.sketch_drafts.is_empty());
}

fn undo_sketch_before_stage_reply(fail_write: bool) {
    let piece = Piece::new(PIECE);
    let mut desk = piece.open();
    if fail_write {
        let store = piece.dir.path().join(".muzdesk");
        std::fs::remove_dir_all(&store).ok();
        std::fs::write(store, "").unwrap();
    }
    desk.rebuild_desk_worker(true);
    let baseline = desk.sketch.notes.clone();
    let lead = desk.selection.track;
    let pad = desk
        .document
        .topology
        .tracks
        .iter()
        .position(|track| track.track_id == "pad")
        .unwrap();
    desk.sketch.delete_note(baseline[0].id).unwrap();
    let staged = desk.stage_sketch_override().unwrap();
    assert!(desk.pending_stage_drafts.contains_key(&staged));

    desk.undo_sketch_edit();
    assert!(!desk.is_sketch_dirty());
    assert!(desk.sketch_drafts.is_empty());
    assert!(desk.wait_for_desk_worker(Duration::from_secs(5)));
    assert!(desk.pending_stage_drafts.is_empty());
    if fail_write {
        assert!(desk.edits.changes.is_empty());
        assert!(
            desk.error_banner
                .as_deref()
                .is_some_and(|message| message.contains("Save edit failed"))
        );
    } else {
        assert_eq!(desk.edits.changes[0].record.ulid, staged);
    }

    desk.sketch_pick_track(pad);
    assert_eq!(desk.sketch.part_id, "pad");
    desk.sketch_pick_track(lead);
    assert!(!desk.is_sketch_dirty());
    assert_eq!(desk.sketch.notes, baseline);
}

#[test]
fn sketch_undo_survives_a_failed_stage() {
    undo_sketch_before_stage_reply(true);
}

#[test]
fn sketch_undo_survives_a_successful_stage() {
    undo_sketch_before_stage_reply(false);
}

#[test]
fn bus_freeze_rejects_outside_taps_without_changing_the_route() {
    let piece = Piece::new(PIECE);
    let mut desk = piece.open();
    let track = desk
        .document
        .topology
        .tracks
        .iter()
        .find(|track| track.track_id == "lead")
        .unwrap();
    let pre_fader = track.instrument_node.unwrap();
    let post_fader = *track.insert_nodes.last().unwrap();
    let master = desk
        .document
        .topology
        .buses
        .iter()
        .find(|bus| bus.bus_id == "master")
        .unwrap()
        .node_id;
    let target = FreezeTarget::Bus("band".into());
    for (from, is_sidechain, expected) in [
        (
            pre_fader,
            false,
            FreezeRejectReason::ExternalSendTap {
                source_track: "lead".into(),
                target_bus: "master".into(),
            },
        ),
        (
            post_fader,
            true,
            FreezeRejectReason::ExternalSidechainTap {
                source_track: "lead".into(),
                target_strip: "master".into(),
            },
        ),
    ] {
        let edge = AudioEdge {
            from,
            to: master,
            gain_db: -12.0,
            is_sidechain,
        };
        desk.document.topology.edges.push(edge.clone());
        assert_eq!(desk.start_freeze(target.clone()), Err(expected));
        assert_eq!(desk.document.topology.edges.pop(), Some(edge));
        assert!(desk.bg_jobs.is_empty());
    }
}

#[test]
fn bounce_over_thirty_seconds_caches_and_mix_edits_mark_it_stale() {
    let piece = Piece::new(&PIECE.replace("tempo 120bpm", "tempo 15bpm"));
    let mut desk = piece.open();
    desk.start_bounce(BounceScope::WholePiece);
    wait_for_job(&mut desk, BgJobKind::Bounce);
    let record = &desk.bounce_history[0];
    assert!(record.duration_secs > 30.0);
    assert!(!record.cached_hit);
    let BounceStatus::Ready(path) = &record.status else {
        panic!("{:?}", desk.bg_job_errors)
    };
    assert!(path.starts_with(piece.dir.path().join("cache/mz/bounces")));
    assert!(path.is_file());
    let path = path.clone();

    let mut reopened = piece.open();
    reopened.set_playback_source_mode(PlaybackSourceMode::Bounce);
    assert!(reopened.active_bounce_record_id().is_none());
    assert!(reopened.active_bg_job_of_kind(&BgJobKind::Bounce).is_some());
    wait_for_job(&mut reopened, BgJobKind::Bounce);
    assert!(reopened.bounce_history[0].cached_hit);
    let receipt = record.artifact.as_ref().unwrap().receipt.as_ref().unwrap();
    assert_eq!(
        reopened.bounce_history[0]
            .artifact
            .as_ref()
            .unwrap()
            .receipt
            .as_ref(),
        Some(receipt)
    );
    assert_eq!(receipt.pcm_sha256.len(), 64);
    assert_eq!(reopened.bounce_history[0].status, BounceStatus::Ready(path));
    assert!(reopened.active_bounce_record_id().is_some());
    assert!(!reopened.transport.playing);
    reopened.toggle_mute(strip(&reopened, "lead"));
    assert!(reopened.bounce_mix_stale);
    assert!(
        reopened
            .active_source_locations(ScoreTick::ZERO)
            .iter()
            .any(|source| source.track_id == "lead")
    );
    reopened.refresh_bounce_for_mix();
    wait_for_job(&mut reopened, BgJobKind::Bounce);
    assert!(!reopened.bounce_mix_stale);
    assert!(!reopened.bounce_history[0].cached_hit);
    assert!(
        !reopened
            .active_source_locations(ScoreTick::ZERO)
            .iter()
            .any(|source| source.track_id == "lead")
    );
}

#[test]
fn late_bounce_after_piece_switch_never_takes_transport() {
    let first = Piece::new(PIECE);
    let second = Piece::new(&PIECE.replace("piece probe", "piece other"));
    let mut desk = first.open();
    desk.start_bounce(BounceScope::WholePiece);
    let stamp = desk
        .bg_jobs
        .values()
        .find(|job| job.kind == BgJobKind::Bounce)
        .unwrap()
        .stamp
        .clone();
    desk.open_piece_path_sync(&second.target);
    let tick = desk.playhead_tick();
    desk.services
        .bg_jobs
        .sender()
        .send(BgCompletion::BounceDone {
            job: stamp,
            result: Ok(BounceJobOutput {
                audio: CachedAudio {
                    receipt: None,
                    path: Some(first.target.clone()),
                    start_frame: 0,
                    pcm: Arc::new((vec![1.0], vec![1.0])),
                },
                revision: 0,
                sample_rate: DEFAULT_SAMPLE_RATE,
                mix_signature: String::new(),
                cached_hit: false,
                start_playing: true,
                audible_tracks: Default::default(),
                damage: None,
            }),
        })
        .unwrap();
    desk.poll_background_jobs();
    assert_eq!(desk.playhead_tick(), tick);
    assert_eq!(
        desk.transport.playback_source_mode,
        PlaybackSourceMode::Auto
    );
    assert!(desk.active_bounce_record_id().is_none());
    assert!(!desk.transport.playing);
    desk.shutdown();
}

#[test]
fn provenance_follows_exact_lines_audibility_and_seeks() {
    let piece = Piece::new(PIECE);
    let mut desk = piece.open();
    let path = piece.target;
    let lead = strip(&desk, "lead");
    let pad = strip(&desk, "pad");
    desk.seek_to_tick(ScoreTick::ZERO);
    desk.play();
    assert!(desk.provenance_exact);
    assert_eq!(desk.active_provenance_lines[&path], [8, 14]);
    let version = desk.provenance_version;
    desk.refresh_provenance(Instant::now() + Duration::from_secs(1), false);
    assert_eq!(desk.provenance_version, version);
    desk.toggle_mute(pad);
    assert_eq!(
        desk.active_source_locations(ScoreTick::ZERO)
            .iter()
            .map(|at| at.line)
            .collect::<Vec<_>>(),
        [8]
    );
    desk.toggle_mute(pad);
    desk.toggle_solo(lead);
    desk.seek_to_tick(ScoreTick(CANONICAL_PPQ * 4));
    assert_eq!(desk.active_provenance_lines[&path], [9]);
    assert!(desk.provenance_exact);
    desk.pause();
    assert!(desk.active_provenance_lines.is_empty());
    assert!(desk.provenance_version > version);
}

#[test]
fn provenance_relocates_memoized_inline_notes_when_lines_move() {
    let piece = Piece::new(PIECE);
    let mut session = CompileSession::new();
    let first = session.compile_target(&piece.target).unwrap();
    let locations = |workspace: &CompiledWorkspace| {
        let topology = ensure_renderable_topology(workspace);
        provenance_index(&muz_perform::PerformancePlan::new(workspace, &topology))[0]
            .notes
            .iter()
            .map(|note| note.location.line)
            .collect::<Vec<_>>()
    };
    assert_eq!(locations(&first), [8, 9]);
    let edited = format!("\n\n{}", PIECE.replace("    | e4:w |", "\n    | e4:w |"));
    std::fs::write(&piece.target, edited).unwrap();
    let second = session.compile_target(&piece.target).unwrap();
    assert_eq!(locations(&second), [10, 12]);
    assert!(session.last_report().part_bodies_recomputed.is_empty());
}

#[test]
fn focus_and_refresh_never_redirect_a_pressed_control() {
    use crate::state::{Control, ControlEdit, FlowDrill};
    use rune::Phase;
    let piece = Piece::new(PIECE);
    let mut desk = piece.open();
    let lead = strip(&desk, "lead");
    let pad = strip(&desk, "pad");
    let pressed = ControlEdit::new(desk.document.source_generation, Control::Gain(lead));
    assert!(pressed.accepts(&mut desk, Phase::Down));
    desk.sketch_pick_track(pad);
    assert_eq!(desk.review.note_scope_track, Some(pad));
    let unrelated = ControlEdit::new(desk.document.source_generation, Control::Gain(pad));
    assert!(!unrelated.accepts(&mut desk, Phase::Move));
    assert!(pressed.accepts(&mut desk, Phase::Up));
    assert!(pressed.accepts(&mut desk, Phase::Down));
    desk.drill_into(FlowDrill::Track(pad));
    let instrument = desk.document.topology.tracks[pad].instrument_node.unwrap();
    desk.open_inspector_for_node(instrument);
    let span = desk.span_for_bars(2, 2);
    desk.set_bar_selection(Some(span));
    let text = PIECE
        .replace("track lead = lead -> synth.studio() -> band @ -6dB\n", "")
        .replace(
            "bus band =",
            "track lead = lead -> synth.studio() -> band @ -6dB\nbus band =",
        );
    std::fs::write(&piece.target, &text).unwrap();
    reload(&mut desk, &piece);
    let new_pad = strip(&desk, "pad");
    assert_ne!(pad, new_pad);
    assert_eq!(desk.selection.track, new_pad);
    assert_eq!(
        desk.selection.device,
        desk.document.topology.tracks[new_pad].instrument_node
    );
    assert_eq!(desk.shell.flow_drill, FlowDrill::Track(new_pad));
    assert_eq!(desk.review.note_scope_track, Some(new_pad));
    assert_eq!(desk.review.note_scope_bars, Some(span));
    assert_eq!(desk.sketch.part_id, "pad");
    assert!(!pressed.accepts(&mut desk, Phase::Up));
    let rebound = ControlEdit::new(desk.document.source_generation, Control::Gain(lead));
    assert!(!rebound.accepts(&mut desk, Phase::Up));
    assert!(desk.edits.changes.is_empty());
    desk.shutdown();
}

#[test]
fn keyboard_focus_during_a_mix_drag_leaves_the_original_strip_as_owner() {
    let piece = Piece::new(PIECE);
    let mut desk = piece.open();
    desk.toggle_dock(crate::state::Dock::Mix);
    desk.shell.rail = Some(crate::state::Rail::Review);
    desk.shell.review_tab = crate::state::ReviewTab::Notes;
    let mut rt = rune::Runtime::new(
        desk,
        crate::view::desk_view,
        (1680., 980.),
        rune::Env::new(true, 1.),
    );
    rt.on_key = Some(crate::keys::on_key);
    rt.frame(0.);
    rt.frame(0.016);
    let (rect, _) = rt.presented("strip-fader-0").expect("first fader");
    let x = rect[0] + rect[2] * 0.5;
    let y = rect[1] + rect[3] * 0.5;
    let gain = rt.state.strips[0].gain_db;
    let other = rt.state.strips[1].gain_db;
    rt.pointer_move(x, y);
    rt.pointer_down(x, y);
    rt.pointer_move(x, y - 5.);
    rt.update(|desk, tx| {
        desk.select_track(1);
        tx.focus("note-draft", true);
    });
    rt.frame(0.016);
    rt.update(|_, tx| {
        assert_eq!(tx.focused(), Some("note-draft"));
    });
    rt.key(rune::KeyEvent {
        key: rune::Key::Delete,
        mods: Default::default(),
    });
    rt.pointer_move(x, y - 14.);
    rt.pointer_up(x, y - 14.);
    rt.frame(0.016);
    assert_eq!(rt.state.selection.track, 1);
    assert!(rt.state.strips[0].gain_db > gain);
    assert_eq!(rt.state.strips[1].gain_db, other);
    rt.state.shutdown();
}

#[test]
fn a_late_render_cannot_take_over_a_newer_bounce_or_move_selection() {
    let piece = Piece::new(PIECE);
    let mut desk = piece.open();
    desk.select_track(strip(&desk, "pad"));
    desk.set_bar_selection(Some(desk.span_for_bars(2, 2)));
    let selection = desk.selection.clone();
    desk.start_freeze_track("lead".into()).unwrap();
    wait_for_job(&mut desk, BgJobKind::Freeze("lead".into()));
    assert_eq!(desk.freeze_status_for("lead"), FreezeStatus::Frozen);
    assert_eq!(desk.selection, selection);
    desk.start_bounce(BounceScope::WholePiece);
    let first = desk
        .bg_jobs
        .values()
        .find(|job| job.kind == BgJobKind::Bounce)
        .unwrap()
        .stamp
        .clone();
    desk.start_bounce(BounceScope::WholePiece);
    wait_for_job(&mut desk, BgJobKind::Bounce);
    let second = desk.active_bounce_record_id().unwrap();
    assert_ne!(first.job_id, second);
    let history = desk.bounce_history.clone();
    desk.complete_bounce(first, Err("late failure".into()));
    assert_eq!(desk.active_bounce_record_id(), Some(second));
    assert_eq!(desk.bounce_history, history);
    assert_eq!(desk.selection, selection);
    desk.shutdown();
}

#[test]
fn unwritable_cache_keeps_a_memory_bounce_and_refuses_persistent_freeze() {
    let piece = Piece::new(PIECE);
    let mut desk = piece.open();
    std::fs::write(piece.dir.path().join("cache"), b"occupied").unwrap();
    desk.start_bounce(BounceScope::WholePiece);
    wait_for_job(&mut desk, BgJobKind::Bounce);
    let record = &desk.bounce_history[0];
    assert_eq!(record.status, BounceStatus::MemoryOnly);
    assert_eq!(desk.active_bounce_record_id(), Some(record.id));
    assert!(record.duration_secs > 4.0);

    std::fs::write(piece.dir.path().join(".muz-freeze"), b"occupied").unwrap();
    desk.start_freeze_track("lead".into()).unwrap();
    wait_for_job(&mut desk, BgJobKind::Freeze("lead".into()));
    assert!(matches!(
        desk.freeze_status_for("lead"),
        FreezeStatus::Failed(_)
    ));
    assert!(desk.frozen_strips.is_empty());
}

/// The piece with `lead` going through a fake plugin. Its id is new each time:
/// stems of an earlier run would be played instead of rendered.
fn open_with_plugin(piece: &Piece) -> (DeskState, Arc<FakePlugin>) {
    let id = format!("test.desk.{}", piece.dir.path().display());
    let plugin = FakePlugin::register(&id, 0);
    let mut workspace = compile_target(&piece.target).unwrap();
    let topology = Arc::make_mut(&mut workspace.topology);
    let lead = topology.tracks.iter().find(|t| t.track_id == "lead");
    let insert = lead.unwrap().insert_nodes[0];
    let device = topology.devices.iter_mut().find(|d| d.node_id == insert);
    let device = device.unwrap();
    device.spec.category = muz_types::DeviceCategory::ExternalPlugin;
    device.plugin_bundle_id = Some(id);
    let mut desk = DeskState::from_compiled_workspace(
        workspace,
        Some(piece.dir.path().to_path_buf()),
        Some(piece.target.clone()),
        true,
        String::new(),
    );
    desk.audio_backend.bounce_cache_dir = Some(piece.dir.path().join("cache/mz/bounces"));
    (desk, plugin)
}

const LEAD_ON_PLUGIN: (&str, &str) = (
    "lead -> synth.studio() -> band",
    "lead -> synth.studio() -> [fx.gain()] -> band",
);

/// Events a plugin lost keep a freeze from being saved only where they are heard.
#[test]
fn a_freeze_is_refused_only_for_losses_it_hears() {
    let piece = Piece::new(&PIECE.replace(LEAD_ON_PLUGIN.0, LEAD_ON_PLUGIN.1));
    let (mut desk, plugin) = open_with_plugin(&piece);
    let mut freeze = |target: FreezeTarget| {
        let id = target.id().to_owned();
        plugin.lose_events(5);
        desk.start_freeze(target).unwrap();
        wait_for_job(&mut desk, BgJobKind::Freeze(id.clone()));
        assert!(!plugin.losing_events(), "{id}: the losses were rendered");
        desk.freeze_status_for(&id)
    };
    assert_eq!(
        freeze(FreezeTarget::Track("pad".into())),
        FreezeStatus::Frozen
    );
    for target in [
        FreezeTarget::Track("lead".into()),
        FreezeTarget::Bus("band".into()),
    ] {
        let FreezeStatus::Failed(why) = freeze(target) else {
            panic!("a damaged freeze was saved");
        };
        assert!(
            why.contains("not saved") && why.contains("`lead.gain`"),
            "{why}"
        );
    }
    assert!(!desk.freeze_path("lead").unwrap().exists());
    assert!(!desk.frozen_strips.contains_key("lead"));
    desk.shutdown();
}

/// A bounce with losses plays, says why it is not saved, and is rendered again.
#[test]
fn a_bounce_that_lost_events_is_not_saved_and_says_why() {
    let piece = Piece::new(&PIECE.replace(LEAD_ON_PLUGIN.0, LEAD_ON_PLUGIN.1));
    let (mut desk, plugin) = open_with_plugin(&piece);
    for _ in 0..2 {
        plugin.lose_events(5);
        desk.start_bounce(BounceScope::WholePiece);
        wait_for_job(&mut desk, BgJobKind::Bounce);
        let record = &desk.bounce_history[0];
        assert_eq!(record.status, BounceStatus::MemoryOnly);
        assert!(!record.cached_hit);
        assert_eq!(desk.active_bounce_record_id(), Some(record.id));
        let [row] = &desk.bg_job_errors[..] else {
            panic!("{:?}", desk.bg_job_errors);
        };
        assert_eq!(row.kind, BgJobKind::Bounce);
        assert!(
            row.message.contains("not saved") && row.message.contains("`lead.gain`"),
            "{}",
            row.message
        );
    }
    // Muted, the track loses events that nobody hears.
    let lead = strip(&desk, "lead");
    desk.strips[lead].mute = true;
    plugin.lose_events(5);
    desk.start_bounce(BounceScope::WholePiece);
    wait_for_job(&mut desk, BgJobKind::Bounce);
    assert!(!plugin.losing_events());
    let status = &desk.bounce_history[0].status;
    assert!(matches!(status, BounceStatus::Ready(_)), "{status:?}");
    desk.strips[lead].mute = false;
    desk.start_bounce(BounceScope::WholePiece);
    wait_for_job(&mut desk, BgJobKind::Bounce);
    assert!(matches!(
        desk.bounce_history[0].status,
        BounceStatus::Ready(_)
    ));
    desk.shutdown();
}
