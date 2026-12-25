//! Daemon attach: mode resolution, the render-job wire form, capture files, and renders
//! through a daemon that match the in-process pipeline sample for sample.

use super::*;
use crate::{DaemonServer, SupervisedWorkerPool};
use muz_render::{PrepareOptions, PreparedRender};
use std::collections::BTreeSet;

const PIECE: &str = r#"piece attach_probe
meter 4/4
tempo 120bpm
form a:1 b:1
tail 0.5s

part lead : Poly {
  score { | c4:q e4:q g4~:h | g4:q a4:e b4:e c5:h | }
  with humanize(time = 6ms, vel = 8%)
}
part bass : Mono {
  score { | c2:h g2:h | f2:w | }
}

track lead_trk = lead -> synth.studio() -> [fx.gain()] -> bus_a
track bass_trk = bass -> synth.studio() -> master @ -8dB
bus bus_a = [fx.gain(gain_db = -2.0dB)] -> master
"#;

fn bits(buffer: &StereoBuffer) -> (Vec<u32>, Vec<u32>) {
    let b = |s: &[f32]| s.iter().map(|x| x.to_bits()).collect();
    (b(&buffer.0), b(&buffer.1))
}

#[test]
fn W_attach_capture_files_round_trip_exact_samples() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("c.f32");
    let buffer = (
        vec![0.0, -0.0, 1.5e-38, f32::MIN_POSITIVE, -1.0],
        vec![0.25, f32::MAX, -f32::MAX, 3.0e-41, 1.0],
    );
    write_capture(&path, &buffer).unwrap();
    assert_eq!(bits(&read_capture(&path).unwrap()), bits(&buffer));
    // A capture is never written over an existing file.
    assert!(write_capture(&path, &buffer).is_err());
    // A truncated capture is refused, not read short.
    let bytes = std::fs::read(&path).unwrap();
    std::fs::write(&path, &bytes[..bytes.len() - 4]).unwrap();
    assert_eq!(
        read_capture(&path).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
}

#[test]
fn W_attach_render_request_survives_the_wire() {
    let dir = tempfile::tempdir().unwrap();
    let piece = dir.path().join("p.mz");
    std::fs::write(&piece, PIECE).unwrap();
    let ws = muz_score::compile_target(&piece).unwrap();
    let requests = [
        RenderRequest::full(),
        RenderRequest::section("b#1", SectionMode::Preview)
            .stems(Selection::Only(BTreeSet::from(["lead_trk".to_owned()])))
            .buses(Selection::All)
            .checkpoints(Checkpoints::Dir(dir.path().join("cp")))
            .only(RenderOnly::Captures)
            .fresh_stem_cache(true)
            .stem_cache(StemCaching::Off),
        RenderRequest {
            scope: RenderScope::Span {
                frames: 100..2000,
                mode: SectionMode::Exact,
            },
            only: RenderOnly::Tracks(BTreeSet::from(["bass_trk".to_owned()])),
            nodes: vec![muz_types::NodeId(3)],
            checkpoints: Checkpoints::Off,
            ..RenderRequest::full()
        },
    ];
    let vocals = VocalPolicy {
        fresh: true,
        preview: false,
        fallback: VocalFallback::AllowBuiltin,
    };
    for request in requests {
        let job = render_job(
            &ws,
            Some(0.25),
            vocals,
            &request,
            dir.path(),
            JobContext::default(),
        );
        let json = serde_json::to_string(&DaemonRequest::Render(job)).unwrap();
        let DaemonRequest::Render(job) = serde_json::from_str(&json).unwrap() else {
            panic!("not a render job");
        };
        assert_eq!(render_request(&job), request);
        assert_eq!(vocal_policy(&job), vocals);
        assert_eq!(job.tail_s, Some(0.25));
        assert_eq!(job.source_digest, source_digest(&ws));
    }
}

#[test]
fn W_attach_forwarded_environment_is_the_render_relevant_set() {
    for name in [
        "HOME",
        "PATH",
        "XDG_CACHE_HOME",
        "XDG_DATA_HOME",
        "XDG_CONFIG_HOME",
        "MZ_STD_DIR",
        "MZ_VOCAL_BACKEND",
    ] {
        assert!(is_forwarded_var(name), "{name}");
    }
    for name in ["LD_PRELOAD", "XDG_RUNTIME_DIR", "SHELL", "MZPROFILE"] {
        assert!(!is_forwarded_var(name), "{name}");
    }
}

/// A daemon serving `root` on a socket in its own runtime directory. These tests send it
/// collaboration requests only, so its worker program is never started.
struct Daemon {
    handle: crate::DaemonHandle,
    socket: PathBuf,
    _runtime: tempfile::TempDir,
}
fn daemon(root: &Path) -> Daemon {
    let runtime = tempfile::tempdir().unwrap();
    let socket = runtime.path().join("mz").join("daemon.sock");
    let pool = SupervisedWorkerPool::new("/nonexistent/mz-daemon", vec![], Duration::from_secs(5));
    let handle = DaemonServer::bind(root, &socket, pool)
        .unwrap()
        .spawn()
        .unwrap();
    Daemon {
        handle,
        socket,
        _runtime: runtime,
    }
}

#[test]
fn W_attach_modes_decide_where_a_command_runs() {
    let project = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let piece = project.path().join("sub").join("p.mz");
    std::fs::create_dir_all(piece.parent().unwrap()).unwrap();
    std::fs::write(&piece, PIECE).unwrap();
    let outside = other.path().join("q.mz");
    std::fs::write(&outside, PIECE).unwrap();

    let empty = tempfile::tempdir().unwrap();
    let nowhere = empty.path().join("daemon.sock");
    let choice = |mode, socket: &Path| DaemonChoice {
        mode,
        socket: Some(socket.to_owned()),
    };
    // No daemon: `Auto` runs in-process, `Require` is a typed error naming the socket.
    assert!(
        attach(
            &choice(DaemonMode::Auto, &nowhere),
            AttachScope::Render(&piece),
            "t"
        )
        .unwrap()
        .is_none()
    );
    let err = attach(
        &choice(DaemonMode::Require, &nowhere),
        AttachScope::Render(&piece),
        "t",
    )
    .unwrap_err();
    assert!(matches!(err, AttachError::NotRunning { .. }), "{err}");
    assert_eq!(err.code(), "E0540");

    let d = daemon(project.path());
    let auto = choice(DaemonMode::Auto, &d.socket);
    let require = choice(DaemonMode::Require, &d.socket);
    let forbid = choice(DaemonMode::Forbid, &d.socket);
    // A piece anywhere under the daemon's root attaches; one elsewhere does not.
    let session = attach(&auto, AttachScope::Render(&piece), "mz render (pid 1)").unwrap();
    assert!(session.is_some_and(|s| s.is_daemon()));
    assert!(
        attach(&auto, AttachScope::Render(&outside), "t")
            .unwrap()
            .is_none()
    );
    let err = attach(&require, AttachScope::Render(&outside), "t").unwrap_err();
    assert!(matches!(err, AttachError::OtherProject { .. }), "{err}");
    // An edit attaches only to the daemon of exactly its root.
    assert!(
        attach(&auto, AttachScope::Edit(piece.parent().unwrap()), "t")
            .unwrap()
            .is_none()
    );
    assert!(
        attach(&auto, AttachScope::Edit(project.path()), "t")
            .unwrap()
            .is_some()
    );
    // `--no-daemon` never connects, but refuses to edit around the daemon's leases.
    assert!(
        attach(&forbid, AttachScope::Render(&piece), "t")
            .unwrap()
            .is_none()
    );
    let err = attach(&forbid, AttachScope::Edit(project.path()), "t").unwrap_err();
    assert!(matches!(err, AttachError::LeaseBypass { .. }), "{err}");
    assert!(
        attach(&forbid, AttachScope::Edit(other.path()), "t")
            .unwrap()
            .is_none()
    );
    // Plugin inspection needs no project.
    assert!(attach(&require, AttachScope::Any, "t").unwrap().is_some());
    drop(d.handle);
}

#[test]
fn W_attach_lease_refusal_names_the_holder() {
    let project = tempfile::tempdir().unwrap();
    let d = daemon(project.path());
    let choice = DaemonChoice {
        mode: DaemonMode::Require,
        socket: Some(d.socket.clone()),
    };
    let mut desk = attach(
        &choice,
        AttachScope::Edit(project.path()),
        "mz desk (pid 77)",
    )
    .unwrap()
    .unwrap();
    desk.acquire_edit_lease().unwrap();
    let mut apply = attach(
        &choice,
        AttachScope::Edit(project.path()),
        "mz apply (pid 78)",
    )
    .unwrap()
    .unwrap();
    let err = apply
        .apply_change("01J00000000000000000000001")
        .unwrap_err();
    assert_eq!(err.code(), Some(&ErrorCode::ActiveAgentLease), "{err}");
    assert!(err.to_string().contains("mz desk (pid 77)"), "{err}");
    // Once the desk lets go, the refusal is about the change, not the lease.
    desk.release_edit_lease().unwrap();
    let err = apply
        .apply_change("01J00000000000000000000001")
        .unwrap_err();
    assert_ne!(err.code(), Some(&ErrorCode::ActiveAgentLease), "{err}");
}

/// The worker's render job and the in-process pipeline produce the same samples, stems,
/// buses, frames and warnings.
#[test]
fn W_attach_render_job_matches_the_in_process_pipeline() {
    let dir = tempfile::tempdir().unwrap();
    let piece = dir.path().join("p.mz");
    std::fs::write(&piece, PIECE).unwrap();
    let ws = muz_score::compile_target(&piece).unwrap();
    let vocals = VocalPolicy::default();
    for (tail, request) in [
        (
            None,
            RenderRequest::full()
                .stems(Selection::All)
                .buses(Selection::All)
                .checkpoints(Checkpoints::Off),
        ),
        (
            Some(0.25),
            RenderRequest::section("b#1", SectionMode::Exact)
                .stems(Selection::Only(BTreeSet::from(["bass_trk".to_owned()])))
                .checkpoints(Checkpoints::Dir(dir.path().join("cp"))),
        ),
        (
            None,
            RenderRequest::section("b#1", SectionMode::Preview)
                .only(RenderOnly::Tracks(BTreeSet::from(["bass_trk".to_owned()]))),
        ),
    ] {
        let mut local_ws = ws.clone();
        let mut topology = request.narrow(&mut local_ws).unwrap();
        if let Some(tail) = tail {
            topology.spine.tail_s = Some(tail);
        }
        let options = PrepareOptions {
            offline: true,
            vocals,
            ..Default::default()
        };
        let local = PreparedRender::prepare(&local_ws, topology, &options)
            .unwrap()
            .render(&request)
            .unwrap();

        let captures = tempfile::tempdir().unwrap();
        let job = render_job(
            &ws,
            tail,
            vocals,
            &request,
            captures.path(),
            current_job_context().unwrap(),
        );
        let response = crate::worker::run_job(dir.path(), DaemonRequest::Render(job)).unwrap();
        let DaemonResponse::Rendered(rendered) = response else {
            panic!("{response:?}");
        };
        let muz_proto::RenderedResult::Master(master) = &rendered.result else {
            panic!("expected PCM")
        };
        assert_eq!(
            bits(&read_capture(Path::new(master)).unwrap()),
            bits(&local.master)
        );
        let ids =
            |pairs: &[(String, String)]| pairs.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>();
        assert_eq!(
            ids(&rendered.stems),
            local.stems.keys().cloned().collect::<Vec<_>>()
        );
        assert_eq!(
            ids(&rendered.buses),
            local.buses.keys().cloned().collect::<Vec<_>>()
        );
        for (id, path) in &rendered.stems {
            assert_eq!(
                bits(&read_capture(Path::new(path)).unwrap()),
                bits(&local.stems[id])
            );
        }
        for (id, path) in &rendered.buses {
            assert_eq!(
                bits(&read_capture(Path::new(path)).unwrap()),
                bits(&local.buses[id])
            );
        }
        assert_eq!(rendered.section, local.section);
        assert_eq!(
            (
                rendered.start_frame,
                rendered.end_frame,
                rendered.tail_frames
            ),
            (local.start_frame, local.end_frame, local.tail_frames)
        );
    }
}

#[test]
fn W_attach_render_job_refuses_other_sources() {
    let dir = tempfile::tempdir().unwrap();
    let piece = dir.path().join("p.mz");
    std::fs::write(&piece, PIECE).unwrap();
    let ws = muz_score::compile_target(&piece).unwrap();
    std::fs::write(&piece, PIECE.replace("c2:h g2:h", "d2:h g2:h")).unwrap();
    let captures = tempfile::tempdir().unwrap();
    let job = render_job(
        &ws,
        None,
        VocalPolicy::default(),
        &RenderRequest::full(),
        captures.path(),
        current_job_context().unwrap(),
    );
    let response = crate::worker::run_job(dir.path(), DaemonRequest::Render(job)).unwrap();
    assert!(
        matches!(&response, DaemonResponse::Error { code, .. } if code == ErrorCode::SourcesChanged.as_str()),
        "{response:?}"
    );
    assert_eq!(std::fs::read_dir(captures.path()).unwrap().count(), 0);
}

#[test]
fn W_attach_render_failures_keep_their_code_and_failed_check() {
    let dir = tempfile::tempdir().unwrap();
    let piece = dir.path().join("p.mz");
    std::fs::write(&piece, PIECE).unwrap();
    let ws = muz_score::compile_target(&piece).unwrap();
    let captures = tempfile::tempdir().unwrap();
    let job = render_job(
        &ws,
        None,
        VocalPolicy::default(),
        &RenderRequest::section("no_such_section", SectionMode::Exact),
        captures.path(),
        current_job_context().unwrap(),
    );
    let response = crate::worker::run_job(dir.path(), DaemonRequest::Render(job)).unwrap();
    let DaemonResponse::RenderFailed(failure) = response else {
        panic!("{response:?}");
    };
    assert_eq!(failure.code, "E0526");
    assert!(
        failure.message.contains("no_such_section"),
        "{}",
        failure.message
    );
    assert!(failure.failed_check.is_none());
    let error = DaemonRenderError::Failed(Box::new(failure));
    assert_eq!(error.code(), "E0526");
    assert!(error.as_failed_check(None).is_none());

    let mut metric = GateMetric::new(
        "render.non_finite",
        "master",
        12.0,
        muz_types::GateSeverity::Fail,
    );
    metric.section = None;
    let error = DaemonRenderError::Failed(Box::new(RenderFailure {
        code: muz_types::DiagCode::E0524,
        message: "non-finite".into(),
        warnings: Vec::new(),
        failed_check: Some(metric),
        diagnostics: Vec::new(),
    }));
    assert_eq!(
        error
            .as_failed_check(Some("a#1"))
            .unwrap()
            .section
            .as_deref(),
        Some("a#1")
    );
}

fn shell_pool(script: &str) -> SupervisedWorkerPool {
    SupervisedWorkerPool::new(
        "/bin/sh",
        vec!["-c".into(), script.into()],
        Duration::from_secs(30),
    )
}

fn inspect_request(env: Vec<(String, String)>) -> DaemonRequest {
    DaemonRequest::InspectPlugin {
        reference: "x".into(),
        context: JobContext {
            cwd: String::new(),
            env,
        },
    }
}

/// A job's worker runs with its client's forwarded environment.
#[test]
fn W_attach_worker_sees_the_client_environment() {
    let pool = shell_pool(
        r#"printf '{"Error":{"code":"probe","message":"%s|%s"}}\n' "$MZ_ATTACH_PROBE" "$LD_ATTACH_PROBE""#,
    );
    let response = pool
        .try_execute(
            Path::new("/"),
            &inspect_request(vec![
                ("MZ_ATTACH_PROBE".into(), "from-client".into()),
                // Not a forwarded name: never reaches the worker.
                ("LD_ATTACH_PROBE".into(), "smuggled".into()),
            ]),
        )
        .unwrap();
    assert_eq!(
        response,
        DaemonResponse::Error {
            code: "probe".into(),
            message: "from-client|".into()
        }
    );
}

/// A job whose client goes away is killed at once instead of running to its timeout, and is
/// not counted as a crash.
#[test]
fn W_attach_cancelled_job_stops_its_worker() {
    let pool = shell_pool("sleep 30");
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let started = std::time::Instant::now();
    let result = std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(200));
            cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        pool.try_execute_cancellable(Path::new("/"), &inspect_request(Vec::new()), &cancel)
    });
    assert!(
        matches!(result, Err(crate::WorkerFailure::Cancelled)),
        "{result:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(pool.worker_crash_count(), 0);
    // A job asked for by a client that is already gone never starts.
    assert!(matches!(
        pool.try_execute_cancellable(Path::new("/"), &inspect_request(Vec::new()), &cancel),
        Err(crate::WorkerFailure::Cancelled)
    ));
}
