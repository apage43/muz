use super::provenance::provenance_index;
use super::*;
use crate::audio_cache::CachedAudio;
use muz_render::RenderScope;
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
        .find(|row| row.id == "true_peak")
        .unwrap();
    assert!(peak.measured.ends_with(" dBTP"));
    assert_eq!(peak.source_line, Some(22));
    assert!(
        report
            .metrics
            .iter()
            .any(|metric| metric.section.as_deref() == Some("main#1") && !metric.passed)
    );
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
    assert_eq!(damaged.freeze_status_for("lead"), FreezeStatus::OutOfDate);
    assert!(damaged.frozen_strips.is_empty());

    std::fs::write(&piece.target, PIECE.replace("e4:w", "f4:w")).unwrap();
    reload(&mut reopened, &piece);
    assert_eq!(reopened.freeze_status_for("lead"), FreezeStatus::OutOfDate);
    assert!(reopened.frozen_strips.is_empty());
}

fn master(desk: &DeskState, freeze: bool) -> Vec<f32> {
    let mut prep = PreparedRender::prepare(
        &desk.workspace,
        desk.topology.clone(),
        &PrepareOptions::default(),
    )
    .unwrap();
    if freeze {
        for (id, input) in desk.frozen_inputs() {
            prep.executor
                .set_frozen_input(id, input.pcm, input.captured);
        }
    }
    let mix = compute_live_mix_state(&desk.topology, &desk.strips);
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
fn bus_freeze_rejects_outside_taps_without_changing_the_route() {
    let piece = Piece::new(PIECE);
    let mut desk = piece.open();
    let track = desk
        .topology
        .tracks
        .iter()
        .find(|track| track.track_id == "lead")
        .unwrap();
    let pre_fader = track.instrument_node.unwrap();
    let post_fader = *track.insert_nodes.last().unwrap();
    let master = desk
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
        desk.topology.edges.push(edge.clone());
        assert_eq!(desk.start_freeze(target.clone()), Err(expected));
        assert_eq!(desk.topology.edges.pop(), Some(edge));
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
    assert!(reopened.bg_jobs.is_empty());
    assert!(reopened.bounce_history[0].cached_hit);
    assert_eq!(reopened.bounce_history[0].status, BounceStatus::Ready(path));
    assert!(reopened.render_play_active);
    assert!(!reopened.playing);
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
            }),
        })
        .unwrap();
    desk.poll_background_jobs();
    assert_eq!(desk.playhead_tick(), tick);
    assert_eq!(desk.playback_source_mode, PlaybackSourceMode::Auto);
    assert!(!desk.render_play_active);
    assert!(!desk.playing);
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
        provenance_index(workspace, &topology)[0]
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
