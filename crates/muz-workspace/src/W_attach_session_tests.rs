//! The daemon's long-lived compile sessions (DESIGN 22, 29): a `Compile` through the daemon
//! reuses everything an edit did not touch, so a whitespace-only edit recomputes nothing.

use super::*;
use crate::{DaemonServer, SupervisedWorkerPool};

const PIECE: &str = r#"piece session_probe

meter 4/4
tempo 120bpm
form intro:2 verse:4

let base_cut: Freq = 1.4kHz

patch lead_tone(cutoff: Freq = 1.2kHz) : Instrument {
  node o = osc.saw(note.freq)
  node f = filter.svf_lp(o, cutoff, q = 0.7)
  out stereo(f * env.adsr(5ms, 80ms, 60%, 120ms) * note.vel)
}

patch pad_tone() : Instrument {
  node o = osc.triangle(note.freq)
  out stereo(o * env.adsr(50ms, 200ms, 70%, 300ms) * note.vel)
}

part lead in verse : Poly {
  score { | c4:q d4:q e4:q f4:q | g4:h e4:h | c4:q d4:q e4:q f4:q | g4:w | }
}

part pad in intro : Poly {
  score { | c3:w | g3:w | }
}

track lead_t = lead -> lead_tone(cutoff = base_cut) -> master @ -3dB
track pad_t = pad -> pad_tone() -> master @ -6dB
"#;

/// A daemon serving `root` on a socket in its own runtime directory. Compiles run in the
/// daemon itself, so its worker program is never started.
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

/// How the compile session names a loaded file.
fn name(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn project() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::write(root.join("p.mz"), PIECE).unwrap();
    (dir, root)
}

#[test]
fn W_attach_whitespace_edit_recomputes_nothing_through_the_daemon() {
    let (_dir, root) = project();
    let piece = root.join("p.mz");
    let daemon = daemon(&root);
    let mut session = Session::connect(&root, ClientConfig::new(&daemon.socket)).unwrap();

    let first = compile(&mut session, &piece).unwrap();
    assert!(first.ok, "{first:?}");
    assert_eq!(first.target, piece.to_string_lossy());
    assert_eq!(first.recompiled.reparsed_files, vec![name(&piece)]);
    assert!(!first.recompiled.analysis_recomputed.is_empty());
    let mut patches = first.recompiled.patches_recomputed.clone();
    patches.sort();
    assert_eq!(
        patches,
        vec![
            format!("{}: lead_tone", name(&piece)),
            format!("{}: pad_tone", name(&piece))
        ]
    );
    let cold = muz_score::compile_target(&piece).unwrap();
    assert_eq!(first.source_digest, Some(source_digest(&cold)));

    // The same sources again: nothing is read or recomputed.
    let again = compile(&mut session, &piece).unwrap();
    assert!(again.recompiled.reparsed_files.is_empty(), "{again:?}");
    assert!(again.recompiled.recomputed_nothing(), "{again:?}");

    // Whitespace and comments between declarations: the file is read again, nothing else.
    for edited in [
        format!("\n\n{PIECE}\n"),
        format!("// a header comment\n{PIECE}"),
        PIECE.replacen(
            "part pad in intro",
            "/* the pad */\n\n   part pad in intro",
            1,
        ),
    ] {
        std::fs::write(&piece, &edited).unwrap();
        let warm = compile(&mut session, &piece).unwrap();
        assert!(warm.ok, "{warm:?}");
        assert_eq!(warm.recompiled.reparsed_files, vec![name(&piece)]);
        assert!(warm.recompiled.recomputed_nothing(), "{warm:?}");
        let cold = muz_score::compile_target(&piece).unwrap();
        assert_eq!(warm.source_digest, Some(source_digest(&cold)));
        assert_eq!(warm.diagnostics, cold.warnings);
    }

    // A real edit to one part recomputes that part, not the patches or the other part.
    let edited = PIECE.replace("| c3:w | g3:w |", "| c3:w | a3:w |");
    std::fs::write(&piece, &edited).unwrap();
    let warm = compile(&mut session, &piece).unwrap();
    let recomputed = warm.recompiled.analysis_recomputed.join("\n");
    assert!(recomputed.contains("pad"), "{warm:?}");
    assert!(!recomputed.contains("lead"), "{warm:?}");
    assert!(warm.recompiled.patches_recomputed.is_empty(), "{warm:?}");
    assert_eq!(daemon.handle.compile_session_targets(), vec![piece.clone()]);
}

#[test]
fn W_attach_daemon_compile_reports_errors_and_refusals() {
    let (_dir, root) = project();
    let piece = root.join("p.mz");
    let daemon = daemon(&root);
    let mut session = Session::connect(&root, ClientConfig::new(&daemon.socket)).unwrap();

    // A compile error is an outcome with its diagnostics, as a cold compile reports them.
    std::fs::write(
        &piece,
        PIECE.replace(
            "lead_tone(cutoff = base_cut)",
            "lead_tone(cutof = base_cut)",
        ),
    )
    .unwrap();
    let failed = compile(&mut session, &piece).unwrap();
    assert!(!failed.ok);
    assert_eq!(failed.source_digest, None);
    assert_eq!(
        failed.diagnostics,
        muz_score::compile_target(&piece).unwrap_err()
    );
    // Fixing it compiles again through the same session.
    std::fs::write(&piece, PIECE).unwrap();
    assert!(compile(&mut session, &piece).unwrap().ok);

    // A client that resolves library modules elsewhere is refused, not served other modules.
    let mut context = current_job_context().unwrap();
    context.env.retain(|(name, _)| name != "HOME");
    context
        .env
        .push(("HOME".into(), "/nonexistent/home".into()));
    let refused = session.request(&DaemonRequest::Compile {
        path: piece.to_string_lossy().into_owned(),
        context,
    });
    match refused {
        Err(ClientError::Daemon { code, message }) => {
            assert_eq!(code, ErrorCode::CompileEnvironment);
            assert!(message.contains("HOME"), "{message}");
        }
        other => panic!("expected compile.environment, got {other:?}"),
    }

    // A piece outside the daemon's project is refused.
    let other = tempfile::tempdir().unwrap();
    let outside = other.path().join("q.mz");
    std::fs::write(&outside, PIECE).unwrap();
    let refused = compile(&mut session, &outside).unwrap_err();
    assert!(
        matches!(&refused, AttachError::Client(ClientError::Daemon { code: ErrorCode::Request, message }) if message.contains("outside")),
        "{refused:?}"
    );

    // Without a daemon there is no compile session to use.
    let mut local = Session::in_process(&root, ClientConfig::new(&daemon.socket)).unwrap();
    assert!(matches!(
        compile(&mut local, &piece),
        Err(AttachError::Client(ClientError::RequiresDaemon {
            request: "Compile"
        }))
    ));
}

#[test]
fn W_attach_daemon_keeps_a_bounded_session_per_piece() {
    let (_dir, root) = project();
    let daemon = daemon(&root);
    let mut session = Session::connect(&root, ClientConfig::new(&daemon.socket)).unwrap();
    let pieces: Vec<PathBuf> = (0..crate::daemon::COMPILE_SESSIONS + 1)
        .map(|i| {
            let piece = root.join(format!("p{i}.mz"));
            std::fs::write(&piece, PIECE).unwrap();
            piece
        })
        .collect();
    for piece in &pieces {
        assert!(compile(&mut session, piece).unwrap().ok);
    }
    // The least recently compiled piece lost its session; the others keep theirs.
    assert_eq!(
        daemon.handle.compile_session_targets(),
        pieces[1..].to_vec()
    );
    let warm = compile(&mut session, &pieces[1]).unwrap();
    assert!(warm.recompiled.reparsed_files.is_empty(), "{warm:?}");
    let cold = compile(&mut session, &pieces[0]).unwrap();
    assert_eq!(cold.recompiled.reparsed_files, vec![name(&pieces[0])]);
}

/// A render worker publishes its progress in the job's capture directory; once the render
/// ends, the region stops claiming to render and keeps the last frame reached.
#[test]
fn W_attach_render_worker_publishes_its_progress() {
    let (_dir, root) = project();
    let piece = root.join("p.mz");
    let ws = muz_score::compile_target(&piece).unwrap();
    let captures = tempfile::tempdir().unwrap();
    assert_eq!(read_render_progress(captures.path()).unwrap(), None);
    let job = render_job(
        &ws,
        None,
        VocalPolicy::default(),
        &RenderRequest {
            receipt: true,
            ..RenderRequest::full().checkpoints(Checkpoints::Off)
        },
        captures.path(),
        current_job_context().unwrap(),
    );
    let response = crate::worker::run_job(&root, DaemonRequest::Render(job)).unwrap();
    let DaemonResponse::Rendered(rendered) = response else {
        panic!("{response:?}");
    };
    let receipt = rendered.receipt.as_ref().unwrap();
    assert_eq!(
        receipt.identity,
        muz_render::recording_identity(&ws.source, &ws.topology.spine)
    );
    assert_eq!(receipt.pcm_sha256.len(), 64);
    let read = read_render_progress(captures.path()).unwrap().unwrap();
    assert!(!read.worker_alive, "the job's writer is gone: {read:?}");
    assert!(read.progress.frame > 0, "{read:?}");
    assert!(read.progress.last_frame >= read.progress.frame, "{read:?}");
    assert!(read.progress.last_frame >= rendered.end_frame, "{read:?}");
    let reader =
        crate::TelemetryShmReader::open(&captures.path().join(RENDER_PROGRESS_FILE)).unwrap();
    assert!(matches!(
        reader.read().unwrap(),
        crate::TelemetryRead::Idle(_)
    ));
}

/// A watcher that stops a daemon render closes the connection: the daemon stops the worker
/// at once (not counted as a crash) and the session works again afterwards.
#[test]
fn W_attach_watched_daemon_render_can_be_cancelled() {
    let (_dir, root) = project();
    let piece = root.join("p.mz");
    let ws = muz_score::compile_target(&piece).unwrap();
    let runtime = tempfile::tempdir().unwrap();
    let socket = runtime.path().join("mz").join("daemon.sock");
    let pool = SupervisedWorkerPool::new(
        "/bin/sh",
        vec!["-c".into(), "sleep 30".into()],
        Duration::from_secs(60),
    );
    let handle = DaemonServer::bind(&root, &socket, pool)
        .unwrap()
        .spawn()
        .unwrap();
    let mut session = Session::connect(&root, ClientConfig::new(&socket)).unwrap();
    let watched = std::sync::atomic::AtomicUsize::new(0);
    let started = std::time::Instant::now();
    let result = render_watched(
        &mut session,
        &ws,
        None,
        VocalPolicy::default(),
        &RenderRequest::full(),
        muz_render::DEFAULT_SAMPLE_RATE,
        &|progress| {
            assert_eq!(progress, None, "this worker publishes nothing");
            watched.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 3
        },
    );
    assert!(
        matches!(result, Err(DaemonRenderError::Cancelled)),
        "{result:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(watched.load(std::sync::atomic::Ordering::SeqCst), 4);
    session.ping().unwrap();
    assert_eq!(handle.worker_crash_count(), 0);
}
