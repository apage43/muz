//! Daemon state machine, telemetry ownership and worker reporting.
use crate::store::ChangeStatus;
use crate::{
    daemon::{ConnectionId, DaemonServer, DaemonState, LeaseKind},
    shm::{TelemetryRead, TelemetryShmReader, TelemetryShmWriter, publish_idle_if_unowned},
    *,
};
use anyhow::Result;
use muz_proto::*;
use muz_types::FencedCommand;
use std::{
    fs,
    os::unix::fs::{FileExt, PermissionsExt},
    path::Path,
    time::Duration,
};
use tempfile::tempdir;

const A: ConnectionId = 1;
const B: ConnectionId = 2;

fn code(result: Result<DaemonResponse>) -> String {
    match result {
        Ok(DaemonResponse::Error { code, .. }) => code,
        Ok(other) => panic!("expected an error, got {other:?}"),
        Err(e) => ErrorCode::of(&e).as_str().to_owned(),
    }
}
fn epoch(response: DaemonResponse) -> u64 {
    match response {
        DaemonResponse::LeaseGranted { lease_epoch, .. }
        | DaemonResponse::Pong { lease_epoch, .. } => lease_epoch,
        other => panic!("{other:?}"),
    }
}
fn change(root: &Path, revision: u64) -> Result<ChangeRecord> {
    Ok(ChangeRecord {
        ulid: generate_ulid(),
        base_revision: revision,
        base_tree_digest: compute_mz_tree_digest(root)?,
        summary: String::new(),
        mutations: vec![],
        target_file: None,
        acknowledged_shared_buses: Vec::new(),
    })
}
fn stage(client_id: u64, lease_epoch: u64, op_id: u64, change: &ChangeRecord) -> DaemonRequest {
    DaemonRequest::StageChange {
        fence: FencedCommand {
            client_id,
            lease_epoch,
            expected_revision: change.base_revision,
            op_id,
        },
        change: change.clone(),
    }
}
const ACCEPTED: DaemonResponse = DaemonResponse::FenceOutcome(FenceVerdict::Accepted);

#[test]
fn transport_lease_does_not_invalidate_edit_lease() -> Result<()> {
    let dir = tempdir()?;
    let mut state = DaemonState::open(dir.path())?;
    let edit = epoch(state.handle(A, DaemonRequest::AcquireEditLease { client_id: 1 })?);
    let transport = epoch(state.handle(B, DaemonRequest::AcquireTransportLease { client_id: 2 })?);
    state.handle(
        B,
        DaemonRequest::ReleaseTransportLease {
            client_id: 2,
            lease_epoch: transport,
        },
    )?;
    epoch(state.handle(B, DaemonRequest::AcquireTransportLease { client_id: 2 })?);
    assert_eq!(state.lease_epoch(), edit);
    let staged = change(dir.path(), 0)?;
    assert_eq!(state.handle(A, stage(1, edit, 1, &staged))?, ACCEPTED);
    state.handle(
        A,
        DaemonRequest::ReleaseEditLease {
            client_id: 1,
            lease_epoch: edit,
        },
    )?;
    // Releasing the edit lease leaves the transport holder alone.
    assert_eq!(state.transport_lease_holder(), Some(2));
    Ok(())
}

#[test]
fn fenced_commands_require_the_edit_lease() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    let mut state = DaemonState::open(root)?;
    let free_epoch = epoch(state.handle(B, DaemonRequest::Ping)?);
    let staged = change(root, 0)?;
    assert_eq!(
        code(state.handle(B, stage(2, free_epoch, 1, &staged))),
        "lease.required"
    );
    let apply = DaemonRequest::ApplyChange {
        fence: FencedCommand {
            client_id: 2,
            lease_epoch: free_epoch,
            expected_revision: 0,
            op_id: 2,
        },
        change_ulid: staged.ulid.clone(),
    };
    assert_eq!(code(state.handle(B, apply)), "lease.required");
    let rebase = DaemonRequest::RebaseChanges {
        fence: FencedCommand {
            client_id: 2,
            lease_epoch: free_epoch,
            expected_revision: 0,
            op_id: 3,
        },
        new_tree_digest: staged.base_tree_digest.clone(),
    };
    assert_eq!(code(state.handle(B, rebase)), "lease.required");
    // Another client's lease is a refusal too, whatever epoch the caller read.
    let edit = epoch(state.handle(A, DaemonRequest::AcquireEditLease { client_id: 1 })?);
    assert_eq!(
        code(state.handle(B, stage(2, edit, 4, &staged))),
        "fence.active_agent_lease"
    );
    assert!(state.store_is_untouched(&staged.ulid));
    Ok(())
}

impl DaemonState {
    fn store_is_untouched(&mut self, ulid: &str) -> bool {
        matches!(
            self.handle(0, DaemonRequest::ListCollaborationRecords),
            Ok(DaemonResponse::CollaborationSnapshot { changes, .. }) if !changes.iter().any(|c| c.ulid == ulid)
        )
    }
}

#[test]
fn client_identity_is_bound_to_its_connection() -> Result<()> {
    let dir = tempdir()?;
    let mut state = DaemonState::open(dir.path())?;
    let edit = epoch(state.handle(A, DaemonRequest::AcquireEditLease { client_id: 7 })?);
    // Another connection cannot claim client 7, so it cannot release or use 7's lease.
    let release = DaemonRequest::ReleaseEditLease {
        client_id: 7,
        lease_epoch: edit,
    };
    assert_eq!(code(state.handle(B, release.clone())), "client.id_in_use");
    let staged = change(dir.path(), 0)?;
    assert_eq!(
        code(state.handle(B, stage(7, edit, 1, &staged))),
        "client.id_in_use"
    );
    // Nor can connection A switch identity.
    assert_eq!(
        code(state.handle(A, DaemonRequest::AcquireTransportLease { client_id: 8 })),
        "client.mismatch"
    );
    assert_eq!(state.edit_lease_holder(), Some(7));
    assert!(matches!(
        state.handle(A, release)?,
        DaemonResponse::LeaseReleased { .. }
    ));
    Ok(())
}

#[test]
fn closing_a_connection_releases_its_leases_and_identity() -> Result<()> {
    let dir = tempdir()?;
    let mut state = DaemonState::open(dir.path())?;
    let edit = epoch(state.handle(A, DaemonRequest::AcquireEditLease { client_id: 1 })?);
    epoch(state.handle(A, DaemonRequest::AcquireTransportLease { client_id: 1 })?);
    assert_eq!(
        code(state.handle(B, DaemonRequest::AcquireEditLease { client_id: 2 })),
        "fence.active_agent_lease"
    );
    let gone = state.disconnect(A);
    assert_eq!(gone.client_id, Some(1));
    assert_eq!(gone.released, [LeaseKind::Edit, LeaseKind::Transport]);
    assert_eq!(state.edit_lease_holder(), None);
    assert_ne!(state.lease_epoch(), edit);
    epoch(state.handle(B, DaemonRequest::AcquireEditLease { client_id: 2 })?);
    // The identity is free again for a reconnecting client 1.
    assert!(matches!(
        state.handle(
            3,
            DaemonRequest::Hello {
                client_id: 1,
                protocol: DAEMON_PROTOCOL_VERSION,
                label: None,
            }
        )?,
        DaemonResponse::Welcome { client_id: 1, .. }
    ));
    assert_eq!(state.disconnect(99), Default::default());
    Ok(())
}

#[test]
fn transport_lease_is_exclusive() -> Result<()> {
    let dir = tempdir()?;
    let mut state = DaemonState::open(dir.path())?;
    let first = epoch(state.handle(A, DaemonRequest::AcquireTransportLease { client_id: 1 })?);
    assert_eq!(
        code(state.handle(B, DaemonRequest::AcquireTransportLease { client_id: 2 })),
        "lease.held"
    );
    // Re-acquiring by the holder is idempotent.
    assert_eq!(
        epoch(state.handle(A, DaemonRequest::AcquireTransportLease { client_id: 1 })?),
        first
    );
    assert_eq!(
        code(state.handle(
            A,
            DaemonRequest::ReleaseTransportLease {
                client_id: 1,
                lease_epoch: first + 1
            }
        )),
        "fence.stale_lease_epoch"
    );
    Ok(())
}

#[test]
fn duplicate_op_id_is_ignored_and_retried_records_are_idempotent() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    let mut state = DaemonState::open(root)?;
    let edit = epoch(state.handle(A, DaemonRequest::AcquireEditLease { client_id: 1 })?);
    let staged = change(root, 0)?;
    assert_eq!(state.handle(A, stage(1, edit, 5, &staged))?, ACCEPTED);
    assert_eq!(
        state.handle(A, stage(1, edit, 5, &staged))?,
        DaemonResponse::FenceOutcome(FenceVerdict::IdempotentDuplicateIgnored)
    );
    // A new op id restaging the identical record (a retry after a daemon restart) is fine.
    assert_eq!(state.handle(A, stage(1, edit, 6, &staged))?, ACCEPTED);
    let changed = ChangeRecord {
        summary: "different".into(),
        ..staged.clone()
    };
    assert_eq!(
        code(state.handle(A, stage(1, edit, 7, &changed))),
        "store.collision"
    );
    let note = NoteRecord {
        ulid: generate_ulid(),
        base_revision: 0,
        section: None,
        span: None,
        part_id: None,
        body: "n".into(),
        attached_changes: vec![],
    };
    for _ in 0..2 {
        assert_eq!(
            state.handle(B, DaemonRequest::RecordNote { note: note.clone() })?,
            ACCEPTED
        );
    }
    let other = NoteRecord {
        body: "m".into(),
        ..note
    };
    assert_eq!(
        code(state.handle(B, DaemonRequest::RecordNote { note: other })),
        "store.collision"
    );
    Ok(())
}

#[test]
fn reused_op_id_with_a_different_command_is_refused_not_ignored() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    let mut state = DaemonState::open(root)?;
    let edit = epoch(state.handle(A, DaemonRequest::AcquireEditLease { client_id: 1 })?);
    let first = change(root, 0)?;
    let second = change(root, 0)?;
    assert_eq!(state.handle(A, stage(1, edit, 5, &first))?, ACCEPTED);
    // Same client and op id, different command: not a retry, so it must not be swallowed.
    assert_eq!(
        code(state.handle(A, stage(1, edit, 5, &second))),
        "fence.op_id_reused"
    );
    assert!(state.store_is_untouched(&second.ulid));
    // A genuine retry stays a duplicate even when it carries a newer lease epoch and revision
    // (the client re-acquired the lease after a reconnect).
    let gone = state.disconnect(A);
    assert_eq!(gone.released, [LeaseKind::Edit]);
    let renewed = epoch(state.handle(B, DaemonRequest::AcquireEditLease { client_id: 1 })?);
    let retry = DaemonRequest::StageChange {
        fence: FencedCommand {
            client_id: 1,
            lease_epoch: renewed,
            expected_revision: 0,
            op_id: 5,
        },
        change: first.clone(),
    };
    assert_eq!(
        state.handle(B, retry)?,
        DaemonResponse::FenceOutcome(FenceVerdict::IdempotentDuplicateIgnored)
    );
    Ok(())
}

#[test]
fn sessions_sharing_a_stable_client_id_do_not_swallow_each_others_ops() -> Result<()> {
    let dir = tempdir()?;
    let project = dir.path().join("project");
    fs::create_dir(&project)?;
    let socket = dir.path().join("run/daemon.sock");
    let _daemon = DaemonServer::bind(&project, &socket, exit_pool())?.spawn()?;
    let config = ClientConfig {
        client_id: Some(42),
        ..ClientConfig::new(&socket)
    };
    // Two successive invocations of a tool that uses a fixed client id.
    for _ in 0..2 {
        let mut session = Session::connect(&project, config.clone())?;
        let staged = change(&project, 0)?;
        assert_eq!(
            session.stage_change(&staged)?,
            crate::client::Fenced::Applied(())
        );
        let records = session.collaboration_records()?;
        assert!(records.changes.iter().any(|c| c.ulid == staged.ulid));
    }
    Ok(())
}

#[test]
fn hello_refuses_another_protocol_version() -> Result<()> {
    let dir = tempdir()?;
    let mut state = DaemonState::open(dir.path())?;
    let hello = DaemonRequest::Hello {
        client_id: 1,
        protocol: DAEMON_PROTOCOL_VERSION + 1,
        label: None,
    };
    assert_eq!(code(state.handle(A, hello)), "daemon.protocol");
    assert_eq!(state.client_of(A), None);
    Ok(())
}

fn playing_frame(n: u64) -> ShmTelemetrySnapshot {
    let mut frame = ShmTelemetrySnapshot {
        playing: 1,
        current_frame: n,
        master_peak_l: 0.5,
        ..Default::default()
    };
    frame.strip_peak_l[0] = 0.25;
    frame
}

/// Leaves `frame` in the region the way a writer that crashed would: no lock held.
fn write_without_lock(path: &Path, frame: ShmTelemetrySnapshot) -> Result<()> {
    eventually(|| Ok(TelemetryShmWriter::try_acquire(path)?.is_some()))?;
    let mut frame = frame;
    frame.magic = SHM_TELEMETRY_MAGIC;
    frame.sequence = 1000;
    let bytes: [u8; size_of::<ShmTelemetrySnapshot>()] = unsafe { std::mem::transmute(frame) };
    fs::OpenOptions::new()
        .write(true)
        .open(path)?
        .write_all_at(&bytes, 0)?;
    Ok(())
}

/// Polls `done` for up to a second. A dropped writer's lock can outlive it for an instant
/// while a child process forked by a concurrently running test has not yet exec'd.
fn eventually(mut done: impl FnMut() -> Result<bool>) -> Result<()> {
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    while !done()? {
        anyhow::ensure!(std::time::Instant::now() < deadline, "condition never held");
        std::thread::sleep(Duration::from_millis(1));
    }
    Ok(())
}

#[test]
fn telemetry_has_one_writer_and_readers_see_liveness() -> Result<()> {
    let dir = tempdir()?;
    let runtime = dir.path().join("not/yet/created");
    let path = runtime.join("telemetry.shm");
    let mut desk = TelemetryShmWriter::create(&path)?;
    assert_eq!(fs::metadata(&runtime)?.permissions().mode() & 0o777, 0o700);
    // A second would-be writer is told the region is owned; it is not an error to exist.
    assert!(TelemetryShmWriter::try_acquire(&path)?.is_none());
    assert!(!publish_idle_if_unowned(&path)?);
    let reader = TelemetryShmReader::open(&path)?;
    desk.publish(&ShmTelemetrySnapshot {
        generation: 37,
        ..playing_frame(64)
    });
    assert!(
        matches!(reader.read()?, TelemetryRead::Live(s) if s.generation == 37 && s.current_frame == 64 && s.playing == 1)
    );
    drop(desk);
    // A writer that goes away publishes a final idle frame.
    eventually(|| {
        Ok(matches!(reader.read()?, TelemetryRead::Idle(s)
            if (s.generation, s.current_frame, s.master_peak_l, s.strip_peak_l[0]) == (0, 64, 0.0, 0.0)))
    })?;
    // A writer that died mid-run leaves "playing" behind: reported as stale, not live.
    write_without_lock(&path, playing_frame(128))?;
    eventually(|| Ok(matches!(reader.read()?, TelemetryRead::Stale(s) if s.current_frame == 128)))?;
    assert!(publish_idle_if_unowned(&path)?);
    eventually(|| Ok(matches!(reader.read()?, TelemetryRead::Idle(s) if s.current_frame == 128)))?;
    Ok(())
}

/// A socket given explicitly in a system directory (`/tmp/x.sock`) is valid: only a directory
/// owned by another ordinary user (a squatted `$XDG_RUNTIME_DIR/mz` or `/tmp/mz-<uid>`) is
/// refused.
#[test]
fn runtime_dir_owned_by_root_is_accepted() -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    for dir in ["/", "/tmp"] {
        let dir = Path::new(dir);
        if fs::metadata(dir).is_ok_and(|m| m.uid() == 0) {
            crate::shm::ensure_runtime_dir(dir)?;
        }
    }
    Ok(())
}

/// The desk calls `TelemetryShmWriter::create` once at start-up. If that lands while the
/// daemon holds the region for its idle publish, the desk must still become the writer.
#[test]
fn engine_starting_during_a_brief_hold_still_becomes_the_writer() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("run/telemetry.shm");
    let brief = TelemetryShmWriter::try_acquire(&path)?.expect("free region");
    let holder = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(10));
        drop(brief);
    });
    let engine = TelemetryShmWriter::create(&path);
    holder.join().unwrap();
    assert!(engine.is_ok(), "{:?}", engine.err());
    // An engine that keeps the region is still exclusive.
    let second = TelemetryShmWriter::create(&path).err().map(|e| e.kind());
    assert_eq!(second, Some(std::io::ErrorKind::WouldBlock));
    Ok(())
}

fn exit_pool() -> SupervisedWorkerPool {
    SupervisedWorkerPool::new(
        "/bin/sh",
        vec!["-c".into(), "exit 1".into()],
        Duration::from_secs(1),
    )
}

#[test]
fn daemon_and_desk_share_telemetry_in_either_start_order() -> Result<()> {
    let dir = tempdir()?;
    let project = dir.path().join("project");
    fs::create_dir(&project)?;
    let runtime = dir.path().join("run");
    let socket = runtime.join("daemon.sock");
    let shm = runtime.join("telemetry.shm");

    // Desk first: the daemon still binds.
    let mut desk = TelemetryShmWriter::create(&shm)?;
    desk.publish(&playing_frame(1));
    let daemon = DaemonServer::bind(&project, &socket, exit_pool())?;
    assert!(matches!(
        TelemetryShmReader::open(&shm)?.read()?,
        TelemetryRead::Live(s) if s.playing == 1
    ));
    drop(desk);
    drop(daemon);

    // Daemon first: the desk still becomes the writer.
    let daemon = DaemonServer::bind(&project, &socket, exit_pool())?;
    let mut desk = None;
    eventually(|| {
        desk = TelemetryShmWriter::try_acquire(&shm)?;
        Ok(desk.is_some())
    })?;
    let mut desk = desk.unwrap();
    desk.publish(&playing_frame(2));
    assert!(matches!(
        TelemetryShmReader::open(&shm)?.read()?,
        TelemetryRead::Live(s) if s.current_frame == 2
    ));
    drop(daemon);
    Ok(())
}

#[test]
fn daemon_bind_publishes_idle_over_a_dead_engine_frame() -> Result<()> {
    let dir = tempdir()?;
    let runtime = dir.path().join("run");
    let shm = runtime.join("telemetry.shm");
    write_without_lock(&shm, playing_frame(9))?;
    let _daemon = DaemonServer::bind(dir.path(), &runtime.join("daemon.sock"), exit_pool())?;
    assert!(matches!(
        TelemetryShmReader::open(&shm)?.read()?,
        TelemetryRead::Idle(s) if s.current_frame == 9
    ));
    Ok(())
}

#[test]
fn second_daemon_on_the_same_socket_is_refused() -> Result<()> {
    let dir = tempdir()?;
    let socket = dir.path().join("run/daemon.sock");
    let _first = DaemonServer::bind(dir.path(), &socket, exit_pool())?;
    let err = DaemonServer::bind(dir.path(), &socket, exit_pool())
        .err()
        .unwrap();
    assert!(matches!(
        err.downcast_ref::<BindError>(),
        Some(BindError::AlreadyRunning { .. })
    ));
    Ok(())
}

#[test]
fn worker_failure_reports_signal_and_stderr_tail() -> Result<()> {
    let dir = tempdir()?;
    let pool = SupervisedWorkerPool::new(
        "/bin/sh",
        vec![
            "-c".into(),
            "echo 'simulated plugin crash' >&2; ulimit -c 0; kill -ABRT $$".into(),
        ],
        Duration::from_secs(5),
    );
    let failure = pool
        .try_execute(dir.path(), &DaemonRequest::Ping)
        .unwrap_err();
    assert!(
        matches!(&failure, WorkerFailure::Signal { signal, stderr_tail } if *signal == libc::SIGABRT && stderr_tail == "simulated plugin crash"),
        "{failure:?}"
    );
    assert_eq!(failure.code(), ErrorCode::WorkerCrashed);
    assert!(failure.to_string().contains("SIGABRT"));
    Ok(())
}

fn sh_pool(script: &str, timeout: Duration) -> SupervisedWorkerPool {
    SupervisedWorkerPool::new("/bin/sh", vec!["-c".into(), script.into()], timeout)
}

/// A job that leaves a child process behind (a plugin helper, a backend server) still holding
/// the worker's output pipe must not turn into a timeout or wait for that child.
#[test]
fn worker_leftover_child_holding_the_pipe_does_not_stall_the_job() -> Result<()> {
    let dir = tempdir()?;
    let timeout = Duration::from_secs(4);
    let answered = sh_pool(
        r#"sleep 30 & echo '{"PluginScanCompleted":{"discovered_count":3}}'"#,
        timeout,
    );
    let started = std::time::Instant::now();
    let response = answered.try_execute(dir.path(), &DaemonRequest::Ping);
    assert!(
        matches!(
            response,
            Ok(DaemonResponse::PluginScanCompleted {
                discovered_count: 3
            })
        ),
        "{response:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );

    // The worker dies without answering while its child keeps the pipe open: reported as the
    // crash it is, at once, not as a timeout.
    let crashed = sh_pool("sleep 30 & ulimit -c 0; kill -ABRT $$", timeout);
    let started = std::time::Instant::now();
    let failure = crashed
        .try_execute(dir.path(), &DaemonRequest::Ping)
        .unwrap_err();
    assert!(
        matches!(failure, WorkerFailure::Signal { signal, .. } if signal == libc::SIGABRT),
        "{failure:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    Ok(())
}

#[test]
fn error_codes_round_trip() {
    for code in [
        "fence.stale_revision",
        "lease.required",
        "worker.panicked",
        "daemon.request",
    ] {
        assert_eq!(ErrorCode::parse(code).as_str(), code);
    }
    assert_eq!(
        ErrorCode::parse("future.code"),
        ErrorCode::Other("future.code".into())
    );
}

/// A worker that never answers, so its job runs until it is cancelled.
fn sleeping_pool() -> SupervisedWorkerPool {
    SupervisedWorkerPool::new(
        "/bin/sh",
        vec!["-c".into(), "sleep 30".into()],
        Duration::from_secs(60),
    )
}

#[test]
fn bind_records_the_daemon_pid_in_the_socket_lock() -> Result<()> {
    let dir = tempdir()?;
    let project = dir.path().join("project");
    fs::create_dir(&project)?;
    let socket = dir.path().join("run/daemon.sock");
    let _daemon = DaemonServer::bind(&project, &socket, exit_pool())?;
    let lock = fs::read_to_string(socket.with_extension("lock"))?;
    assert_eq!(lock.trim(), std::process::id().to_string());
    Ok(())
}

#[test]
fn shutdown_waits_for_jobs_unless_forced_and_force_cancels_them() -> Result<()> {
    let dir = tempdir()?;
    let project = dir.path().join("project");
    fs::create_dir(&project)?;
    let socket = dir.path().join("run/daemon.sock");
    let _daemon = DaemonServer::bind(&project, &socket, sleeping_pool())?.spawn()?;

    let mut desk = Session::connect(
        &project,
        ClientConfig {
            label: Some("mz desk (test)".into()),
            ..ClientConfig::new(&socket)
        },
    )?;
    let job = {
        let socket = socket.clone();
        std::thread::spawn(move || {
            let mut conn = DaemonClient::connect(&socket).unwrap();
            conn.call(
                &DaemonRequest::ScanPlugins {
                    search_dirs: vec![],
                },
                Duration::from_secs(30),
            )
        })
    };
    let status = |socket: &Path| -> Result<DaemonStatus> {
        match DaemonClient::connect(socket)?.call(&DaemonRequest::Status, Duration::from_secs(5))? {
            DaemonResponse::Status(status) => Ok(status),
            other => anyhow::bail!("unexpected {other:?}"),
        }
    };
    eventually(|| Ok(status(&socket)?.jobs == 1))?;
    let now = status(&socket)?;
    assert_eq!(now.clients, vec!["mz desk (test)".to_owned()]);
    assert_eq!(now.pid, std::process::id());

    let mut control = DaemonClient::connect(&socket)?;
    let refused = control.call(
        &DaemonRequest::Shutdown { force: false },
        Duration::from_secs(5),
    )?;
    assert!(
        matches!(&refused, DaemonResponse::Error { code, message }
            if code == "daemon.busy" && message.contains("mz desk (test)")),
        "{refused:?}"
    );
    let started = std::time::Instant::now();
    assert_eq!(
        control.call(
            &DaemonRequest::Shutdown { force: true },
            Duration::from_secs(5)
        )?,
        DaemonResponse::ShuttingDown {
            pid: std::process::id()
        }
    );
    let cancelled = job.join().unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the forced stop cancelled the job"
    );
    assert!(
        !matches!(cancelled, Ok(DaemonResponse::PluginScanCompleted { .. })),
        "{cancelled:?}"
    );
    eventually(|| Ok(!socket.exists()))?;
    assert!(desk.ping().is_err());
    Ok(())
}

fn restarted(root: &Path) -> Result<(DaemonState, FencedCommand)> {
    let mut daemon = DaemonState::open(root)?;
    let lease_epoch = epoch(daemon.handle(A, DaemonRequest::AcquireEditLease { client_id: 1 })?);
    let fence = FencedCommand {
        client_id: 1,
        lease_epoch,
        op_id: 1,
        expected_revision: daemon.revision(),
    };
    Ok((daemon, fence))
}

fn gain_change(root: &Path) -> Result<ChangeRecord> {
    let mut proposal = change(root, 0)?;
    proposal
        .mutations
        .push(ChangeMutation::Param(ParamOverrideOp {
            scope: None,
            node_path: "level".into(),
            param_id: "level".into(),
            param: muz_types::ParamIdx(0),
            from_value: 1.,
            to_value: 2.,
        }));
    Ok(proposal)
}

#[test]
fn receipts_survive_restarts_without_replaying_acknowledged_or_discarded_edits() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    let path = root.join("level.mz");
    fs::write(&path, "let level = 1\n")?;
    let edit = gain_change(root)?;
    let (mut daemon, fence) = restarted(root)?;
    let stage_edit = DaemonRequest::StageChange {
        fence,
        change: edit.clone(),
    };
    let duplicate = DaemonResponse::FenceOutcome(FenceVerdict::IdempotentDuplicateIgnored);
    assert_eq!(daemon.handle(A, stage_edit.clone())?, ACCEPTED);
    drop(daemon);

    let (mut daemon, renewed) = restarted(root)?;
    assert_eq!(daemon.handle(A, stage_edit.clone())?, duplicate);
    let other = gain_change(root)?;
    assert_eq!(
        code(daemon.handle(A, stage(1, renewed.lease_epoch, 1, &other))),
        "fence.op_id_reused"
    );
    let apply = |fence| DaemonRequest::ApplyChange {
        fence: FencedCommand { op_id: 2, ..fence },
        change_ulid: edit.ulid.clone(),
    };
    assert_eq!(
        code(daemon.handle(A, apply(fence))),
        "fence.stale_lease_epoch"
    );
    assert_eq!(daemon.handle(A, apply(renewed))?, ACCEPTED);
    drop(daemon);

    let (mut daemon, latest) = restarted(root)?;
    assert_eq!(daemon.handle(A, apply(latest))?, duplicate);
    assert_eq!(daemon.handle(A, stage_edit)?, duplicate);
    assert_eq!(daemon.revision(), 1);
    assert_eq!(fs::read_to_string(&path)?, "let level = 2\n");

    let pending = change(root, 1)?;
    let request = stage(1, latest.lease_epoch, 3, &pending);
    // The caller never received a response. An offline discard must win over any retry.
    daemon.handle(A, request.clone())?;
    drop(daemon);
    let offline = CollaborationStore::open(root)?;
    offline.discard_staged_change(&pending.ulid)?;
    let (mut daemon, _) = restarted(root)?;
    assert_eq!(daemon.handle(A, request)?, duplicate);
    assert!(offline.list_changes()?.is_empty());
    assert_eq!(
        offline.change_status(&pending.ulid)?,
        ChangeStatus::Discarded
    );
    Ok(())
}

#[test]
fn independent_sessions_racing_the_same_operation_publish_once() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    let proposal = change(root, 0)?;
    let sync = std::sync::Barrier::new(2);
    let run = || -> Result<DaemonResponse> {
        let (mut daemon, f) = restarted(root)?;
        sync.wait();
        daemon.handle(A, stage(1, f.lease_epoch, f.op_id, &proposal))
    };
    let outcomes = std::thread::scope(|s| {
        let first = s.spawn(run);
        let second = run();
        Ok::<_, anyhow::Error>([first.join().unwrap()?, second?])
    })?;
    assert!(outcomes.contains(&ACCEPTED));
    assert!(outcomes.contains(&DaemonResponse::FenceOutcome(
        FenceVerdict::IdempotentDuplicateIgnored
    )));
    assert_eq!(
        CollaborationStore::open(root)?.list_changes()?,
        vec![proposal]
    );
    Ok(())
}

#[test]
fn interrupted_rebase_recovers_exactly_one_successor_even_after_an_offline_edit() -> Result<()> {
    for boundary in 0..20 {
        let dir = tempdir()?;
        let root = dir.path();
        let path = root.join("level.mz");
        fs::write(&path, "let level = 1\n")?;
        let store = CollaborationStore::open(root)?;
        let original = gain_change(root)?;
        store.stage_change(&original)?;
        fs::write(&path, "// moved\nlet level = 1\n")?;
        let digest = compute_mz_tree_digest(root)?;
        let (mut daemon, fence) = restarted(root)?;
        let request = DaemonRequest::RebaseChanges {
            fence,
            new_tree_digest: digest.clone(),
        };
        crate::store::INTERRUPT_AFTER.set(Some(boundary));
        let attempt = daemon.handle(A, request.clone());
        crate::store::INTERRUPT_AFTER.set(None);
        drop(daemon);
        if let Err(err) = &attempt {
            assert!(err.to_string().contains("simulated publication"), "{err:#}");
        }
        let (mut daemon, _) = restarted(root)?;
        let edits = store.list_changes()?;
        assert_eq!(edits.len(), 1);
        let id = &edits[0].ulid;
        assert_ne!(id, &original.ulid);
        assert_eq!(
            store.change_status(&original.ulid)?,
            ChangeStatus::Superseded { by: id.clone() }
        );
        assert_eq!(store.load_change(&original.ulid)?, original);
        assert_eq!(edits[0].base_tree_digest, digest);
        let offline = gain_change(root)?;
        store.stage_change(&offline)?;
        assert_eq!(
            daemon.handle(A, request)?,
            DaemonResponse::FenceOutcome(FenceVerdict::IdempotentDuplicateIgnored)
        );
        assert_eq!(store.list_changes()?.len(), 2);
        assert_eq!(store.apply_staged_change(id, 1, None)?, 1);
        assert_eq!(fs::read_to_string(&path)?, "// moved\nlet level = 2\n");
        if attempt.is_ok() {
            assert!(boundary >= 4);
            return Ok(());
        }
    }
    panic!("rebase did not finish")
}
