//! Service-level tests of `mz-daemon` on a temporary socket inside a temporary runtime
//! directory. Custom harness: the binary also acts as a fault-injecting supervised worker
//! (`--fault-worker`) and as a client process that holds the edit lease until it is killed
//! (`--lease-holder SOCKET ROOT`).
#![allow(non_snake_case)]
use anyhow::{Context, Result, bail, ensure};
use muz_proto::*;
use muz_types::ParamIdx;
use muz_workspace::{
    ClientConfig, ClientError, DaemonHandle, DaemonServer, ErrorCode, Fallback, Session,
    SupervisedWorkerPool, TelemetryRead, TelemetryShmWriter,
    client::{Fenced, probe, read_telemetry},
    compute_mz_tree_digest, generate_ulid,
    live_process::{LiveProcess, worker_channel},
    telemetry_shm_path,
    worker::{run_job, worker_main_with},
};
use std::{
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::{
        fs::{FileExt, FileTypeExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Barrier, Mutex},
    thread,
    time::{Duration, Instant},
};
use tempfile::TempDir;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--fault-worker") => return fault_worker(),
        Some("live-engine") => return echo_engine().unwrap(),
        Some("--embedded-handoff") => return embedded_handoff().unwrap(),
        Some("--lease-holder") => {
            if let Err(e) = lease_holder(Path::new(&args[1]), Path::new(&args[2])) {
                eprintln!("{e:#}");
                std::process::exit(2);
            }
            return;
        }
        _ => {}
    }
    let filter = args.iter().find(|a| !a.starts_with('-'));
    type Test = (&'static str, fn() -> Result<()>);
    let tests: &[Test] = &[
        ("D_live_detached_shutdown_and_crash", detached_live),
        ("D_live_attached_transport_and_daemon_death", attached_live),
        (
            "D_live_embedded_listener_handoff",
            embedded_listener_handoff,
        ),
        (
            "D_daemon_two_clients_contend_for_the_edit_lease",
            two_clients_contend_for_the_edit_lease,
        ),
        (
            "D_daemon_disconnecting_or_crashed_client_releases_the_edit_lease",
            disconnecting_or_crashed_client_releases_the_edit_lease,
        ),
        (
            "D_daemon_disconnect_during_a_job_releases_the_lease_at_once",
            disconnect_during_a_job_releases_the_lease_at_once,
        ),
        (
            "D_daemon_real_binary_replaces_a_stale_socket_and_reports_status",
            real_binary_replaces_a_stale_socket_and_reports_status,
        ),
        (
            "D_daemon_attach_falls_back_in_process",
            attach_falls_back_in_process,
        ),
        (
            "D_daemon_retry_after_lost_response_applies_once",
            retry_after_lost_response_applies_once,
        ),
        (
            "D_daemon_aborting_and_panicking_jobs_are_reported",
            aborting_and_panicking_jobs_are_reported,
        ),
        (
            "D_daemon_transport_holder_crash_publishes_idle_telemetry",
            transport_holder_crash_publishes_idle_telemetry,
        ),
    ];
    let (mut passed, mut failed) = (0, 0);
    for (name, test) in tests {
        if filter.is_some_and(|f| !name.contains(f.as_str())) {
            continue;
        }
        match std::panic::catch_unwind(test) {
            Ok(Ok(())) => {
                passed += 1;
                println!("test {name} ... ok");
            }
            Ok(Err(e)) => {
                failed += 1;
                println!("test {name} ... FAILED\n{e:?}");
            }
            Err(_) => {
                failed += 1;
                println!("test {name} ... FAILED (panicked)");
            }
        }
    }
    println!("\ntest result: {passed} passed; {failed} failed");
    if failed > 0 {
        std::process::exit(1);
    }
}

fn fault_worker() {
    let result = worker_main_with(|request| match &request {
        DaemonRequest::ScanPlugins { search_dirs } if search_dirs == &["abort"] => {
            eprintln!("simulated abort");
            let none = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            unsafe { libc::setrlimit(libc::RLIMIT_CORE, &none) };
            std::process::abort()
        }
        DaemonRequest::ScanPlugins { search_dirs } if search_dirs == &["slow"] => {
            thread::sleep(Duration::from_secs(3));
            run_job(
                Path::new("."),
                DaemonRequest::ScanPlugins {
                    search_dirs: vec![],
                },
            )
        }
        DaemonRequest::ScanPlugins { search_dirs } if search_dirs == &["panic"] => {
            panic!("simulated job panic")
        }
        _ => run_job(Path::new("."), request),
    });
    if result.is_err() {
        std::process::exit(2);
    }
}

fn lease_holder(socket: &Path, root: &Path) -> Result<()> {
    let mut session = Session::connect(root, ClientConfig::new(socket))?;
    session.acquire_edit_lease()?;
    println!("held {}", session.client_id());
    std::io::stdout().flush()?;
    loop {
        thread::sleep(Duration::from_secs(3600));
    }
}

struct Fixture {
    _dir: TempDir,
    root: PathBuf,
    runtime: PathBuf,
    socket: PathBuf,
}
fn fixture() -> Result<Fixture> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("project");
    fs::create_dir(&root)?;
    fs::write(root.join("a.mz"), "let a = 25%\n")?;
    let root = root.canonicalize()?;
    // Not created here: the daemon (or whoever needs it first) creates the runtime directory.
    let runtime = dir.path().join("run");
    let socket = runtime.join("daemon.sock");
    Ok(Fixture {
        _dir: dir,
        root,
        runtime,
        socket,
    })
}
impl Fixture {
    fn config(&self) -> ClientConfig {
        ClientConfig {
            request_timeout: Duration::from_secs(10),
            job_timeout: Duration::from_secs(60),
            ..ClientConfig::new(&self.socket)
        }
    }
    fn daemon(&self) -> Result<DaemonHandle> {
        let pool = SupervisedWorkerPool::new(
            std::env::current_exe()?,
            vec!["--fault-worker".into()],
            Duration::from_secs(30),
        );
        Ok(DaemonServer::bind(&self.root, &self.socket, pool)?.spawn()?)
    }
    fn param_change(&self, base_revision: u64) -> Result<ChangeRecord> {
        Ok(ChangeRecord {
            ulid: generate_ulid(),
            base_revision,
            base_tree_digest: compute_mz_tree_digest(&self.root)?,
            summary: String::new(),
            mutations: vec![ChangeMutation::Param(ParamOverrideOp {
                scope: None,
                node_path: "a".into(),
                param: ParamIdx(0),
                param_id: "a".into(),
                from_value: 0.25,
                to_value: 0.5,
            })],
            target_file: None,
            acknowledged_shared_buses: Vec::new(),
        })
    }
    fn source(&self) -> Result<String> {
        Ok(fs::read_to_string(self.root.join("a.mz"))?)
    }
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        ensure!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

fn expect_code<T: std::fmt::Debug>(
    result: Result<T, ClientError>,
    code: ErrorCode,
) -> Result<String> {
    match result {
        Err(ClientError::Daemon { code: got, message }) if got == code => Ok(message),
        other => bail!("expected {code}, got {other:?}"),
    }
}

/// Kills the child process when dropped.
struct Reaper(Child);
impl Drop for Reaper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn two_clients_contend_for_the_edit_lease() -> Result<()> {
    let f = fixture()?;
    let daemon = f.daemon()?;
    let barrier = Arc::new(Barrier::new(2));
    let contenders: Vec<_> = (0..2)
        .map(|_| {
            let mut session = Session::connect(&f.root, f.config())?;
            let barrier = barrier.clone();
            Ok(thread::spawn(move || {
                barrier.wait();
                let lease = session.acquire_edit_lease();
                (session, lease)
            }))
        })
        .collect::<Result<_>>()?;
    let mut results: Vec<_> = contenders.into_iter().map(|h| h.join().unwrap()).collect();
    results.sort_by_key(|(_, lease)| lease.is_err());
    let (mut loser, loser_lease) = results.pop().unwrap();
    let (mut winner, winner_lease) = results.pop().unwrap();
    ensure!(winner_lease.is_ok(), "nobody won the edit lease");
    expect_code(loser_lease, ErrorCode::ActiveAgentLease)?;
    ensure!(winner.is_daemon() && loser.is_daemon());
    assert_eq!(daemon.lease_holders().0, Some(winner.client_id()));

    let change = f.param_change(0)?;
    expect_code(loser.stage_change(&change), ErrorCode::ActiveAgentLease)?;
    assert_eq!(winner.stage_change(&change)?, Fenced::Applied(()));
    expect_code(
        loser.apply_change(&change.ulid),
        ErrorCode::ActiveAgentLease,
    )?;
    assert_eq!(f.source()?, "let a = 25%\n");
    assert_eq!(winner.apply_change(&change.ulid)?, 1);
    assert_eq!(f.source()?, "let a = 50%\n");
    winner.release_edit_lease()?;
    assert_eq!(daemon.lease_holders().0, None);
    loser.acquire_edit_lease()?;
    assert_eq!(daemon.lease_holders().0, Some(loser.client_id()));
    Ok(())
}

fn disconnecting_or_crashed_client_releases_the_edit_lease() -> Result<()> {
    let f = fixture()?;
    let daemon = f.daemon()?;
    let mut other = Session::connect(&f.root, f.config())?;

    // A client that goes away without releasing.
    let mut leaver = Session::connect(&f.root, f.config())?;
    leaver.acquire_edit_lease()?;
    expect_code(other.acquire_edit_lease(), ErrorCode::ActiveAgentLease)?;
    drop(leaver);
    wait_until("lease release on disconnect", || {
        daemon.lease_holders().0.is_none()
    })?;

    // A client process killed while holding it.
    let mut child = Reaper(
        Command::new(std::env::current_exe()?)
            .arg("--lease-holder")
            .arg(&f.socket)
            .arg(&f.root)
            .stdout(Stdio::piped())
            .spawn()?,
    );
    let mut line = String::new();
    BufReader::new(child.0.stdout.take().context("stdout")?).read_line(&mut line)?;
    let holder: u64 = line
        .strip_prefix("held ")
        .context("lease holder output")?
        .trim()
        .parse()?;
    assert_eq!(daemon.lease_holders().0, Some(holder));
    expect_code(other.acquire_edit_lease(), ErrorCode::ActiveAgentLease)?;
    child.0.kill()?;
    child.0.wait()?;
    wait_until("lease release after client crash", || {
        daemon.lease_holders().0.is_none()
    })?;
    other.acquire_edit_lease()?;
    let change = f.param_change(0)?;
    other.stage_change(&change)?;
    assert_eq!(other.apply_change(&change.ulid)?, 1);
    Ok(())
}

fn real_binary_replaces_a_stale_socket_and_reports_status() -> Result<()> {
    let f = fixture()?;
    let bin = env!("CARGO_BIN_EXE_mz-daemon");
    let start = || -> Result<Reaper> {
        Ok(Reaper(
            Command::new(bin)
                .arg(&f.root)
                .arg(&f.socket)
                .stderr(Stdio::null())
                .spawn()?,
        ))
    };
    let running = || probe(&f.socket, Duration::from_secs(2)).ok().flatten();
    let mut first = start()?;
    wait_until("daemon start", || running().is_some())?;
    let info = running().context("probe")?;
    assert_eq!((info.root.as_path(), info.revision), (f.root.as_path(), 0));

    // A second daemon on the same socket refuses; the first keeps serving.
    let second = Command::new(bin).arg(&f.root).arg(&f.socket).output()?;
    ensure!(!second.status.success(), "second daemon started");
    ensure!(running().is_some(), "first daemon stopped serving");

    // The status consumer reads the daemon and the telemetry the daemon published.
    let status = Command::new(bin).arg("--status").arg(&f.socket).output()?;
    ensure!(status.status.success());
    let status: serde_json::Value = serde_json::from_slice(&status.stdout)?;
    assert_eq!(status["daemon"]["running"], true);
    assert_eq!(status["daemon"]["root"], f.root.to_str().unwrap());
    assert_eq!(status["telemetry"]["state"], "idle");

    // SIGKILL leaves the socket behind: nobody listens, clients fall back, a new daemon binds.
    first.0.kill()?;
    first.0.wait()?;
    ensure!(fs::symlink_metadata(&f.socket)?.file_type().is_socket());
    ensure!(running().is_none());
    let session = Session::attach(&f.root, f.config())?;
    ensure!(!session.is_daemon());
    assert_eq!(session.fallback(), Some(&Fallback::NotRunning));
    drop(session);
    let _again = start()?;
    wait_until("daemon restart over a stale socket", || running().is_some())?;
    ensure!(Session::attach(&f.root, f.config())?.is_daemon());
    Ok(())
}

fn attach_falls_back_in_process() -> Result<()> {
    let f = fixture()?;
    let mut session = Session::attach(&f.root, f.config())?;
    ensure!(!session.is_daemon());
    assert_eq!(session.fallback(), Some(&Fallback::NotRunning));
    let change = f.param_change(0)?;
    assert_eq!(session.stage_change(&change)?, Fenced::Applied(()));
    assert_eq!(session.apply_change(&change.ulid)?, 1);
    assert_eq!(f.source()?, "let a = 50%\n");
    assert_eq!(session.edit_lease(), None);
    match session.request(&DaemonRequest::CheckTarget {
        path: "a.mz".into(),
    }) {
        Err(ClientError::RequiresDaemon { .. }) => {}
        other => bail!("expected RequiresDaemon, got {other:?}"),
    }

    // A daemon serving another project on the socket is not used for this one.
    let other = fixture()?;
    let pool = SupervisedWorkerPool::new("/bin/false", vec![], Duration::from_secs(1));
    let _daemon = DaemonServer::bind(&other.root, &f.socket, pool)?.spawn()?;
    let session = Session::attach(&f.root, f.config())?;
    assert_eq!(
        session.fallback(),
        Some(&Fallback::OtherRoot {
            daemon_root: other.root.clone()
        })
    );
    match Session::connect(&f.root, f.config()) {
        Err(ClientError::WrongRoot { daemon_root, .. }) => assert_eq!(daemon_root, other.root),
        other => bail!("expected WrongRoot, got {:?}", other.err()),
    }
    Ok(())
}

/// Relays the line protocol but swallows the first response to each request whose frame
/// contains one of `markers`, closing both sides as a crash or network fault would.
fn lossy_proxy(listen: &Path, upstream: PathBuf, markers: &[&str]) -> Result<()> {
    let listener = UnixListener::bind(listen)?;
    let armed = Arc::new(Mutex::new(
        markers.iter().map(|m| m.to_string()).collect::<Vec<_>>(),
    ));
    thread::spawn(move || {
        for client in listener.incoming() {
            let (Ok(client), Ok(daemon)) = (client, UnixStream::connect(&upstream)) else {
                break;
            };
            let armed = armed.clone();
            thread::spawn(move || -> std::io::Result<()> {
                let mut from_client = BufReader::new(client.try_clone()?);
                let mut from_daemon = BufReader::new(daemon.try_clone()?);
                let (mut client, mut daemon) = (client, daemon);
                loop {
                    let mut request = String::new();
                    if from_client.read_line(&mut request)? == 0 {
                        break;
                    }
                    daemon.write_all(request.as_bytes())?;
                    let mut response = String::new();
                    if from_daemon.read_line(&mut response)? == 0 {
                        break;
                    }
                    let mut armed = armed.lock().unwrap();
                    if let Some(i) = armed.iter().position(|m| request.contains(m.as_str())) {
                        armed.remove(i);
                        let _ = client.shutdown(std::net::Shutdown::Both);
                        let _ = daemon.shutdown(std::net::Shutdown::Both);
                        break;
                    }
                    drop(armed);
                    client.write_all(response.as_bytes())?;
                }
                Ok(())
            });
        }
    });
    Ok(())
}

fn retry_after_lost_response_applies_once() -> Result<()> {
    let f = fixture()?;
    let _daemon = f.daemon()?;
    let proxy = f.runtime.join("proxy.sock");
    lossy_proxy(&proxy, f.socket.clone(), &["StageChange", "ApplyChange"])?;
    let mut session = Session::connect(
        &f.root,
        ClientConfig {
            socket: proxy,
            ..f.config()
        },
    )?;
    let change = f.param_change(0)?;
    // The daemon staged it, the response was lost; the retry with the same op id is
    // recognised instead of being executed again.
    assert_eq!(session.stage_change(&change)?, Fenced::DuplicateIgnored);
    assert_eq!(session.apply_change(&change.ulid)?, 1);
    assert_eq!(f.source()?, "let a = 50%\n");
    let store = muz_workspace::CollaborationStore::open(&f.root)?;
    assert_eq!(store.revision()?, 1);
    // Applied records leave the staged list; the one record is in the history once.
    assert!(session.collaboration_records()?.changes.is_empty());
    assert_eq!(
        store.change_history()?,
        [(muz_workspace::store::ChangeStatus::Applied, change)]
    );
    Ok(())
}

fn aborting_and_panicking_jobs_are_reported() -> Result<()> {
    let f = fixture()?;
    let daemon = f.daemon()?;
    let mut session = Session::connect(&f.root, f.config())?;
    let scan = |dir: &str| DaemonRequest::ScanPlugins {
        search_dirs: if dir.is_empty() {
            vec![]
        } else {
            vec![dir.into()]
        },
    };
    let message = expect_code(session.request(&scan("abort")), ErrorCode::WorkerCrashed)?;
    ensure!(
        message.contains("SIGABRT") && message.contains("simulated abort"),
        "{message}"
    );
    let message = expect_code(session.request(&scan("panic")), ErrorCode::WorkerPanicked)?;
    ensure!(message.contains("simulated job panic"), "{message}");
    // The daemon, the pool and the connection survive; the next job runs the real worker.
    assert_eq!(
        session.request(&scan(""))?,
        DaemonResponse::PluginScanCompleted {
            discovered_count: 0
        }
    );
    assert_eq!(daemon.worker_crash_count(), 1);
    session.ping()?;
    Ok(())
}

/// Leaves a "playing" frame in the region as an engine that crashed would (no lock held).
fn dead_engine_frame(path: &Path) -> Result<()> {
    // The region can stay locked for an instant after a writer closed it (see `eventually`).
    wait_until("telemetry region free", || {
        matches!(TelemetryShmWriter::try_acquire(path), Ok(Some(_)))
    })?;
    let frame = ShmTelemetrySnapshot {
        sequence: 10,
        playing: 1,
        current_frame: 4800,
        master_peak_l: 0.5,
        ..Default::default()
    };
    let bytes: [u8; size_of::<ShmTelemetrySnapshot>()] = unsafe { std::mem::transmute(frame) };
    fs::OpenOptions::new()
        .write(true)
        .open(path)?
        .write_all_at(&bytes, 0)?;
    Ok(())
}

fn transport_holder_crash_publishes_idle_telemetry() -> Result<()> {
    let f = fixture()?;
    let _daemon = f.daemon()?;
    let mut engine = Session::connect(&f.root, f.config())?;
    engine.acquire_transport_lease()?;
    let mut observer = Session::connect(&f.root, f.config())?;
    expect_code(observer.acquire_transport_lease(), ErrorCode::LeaseHeld)?;
    dead_engine_frame(&telemetry_shm_path(Some(&f.runtime)))?;
    ensure!(matches!(observer.telemetry()?, TelemetryRead::Stale(s) if s.current_frame == 4800));
    drop(engine);
    wait_until(
        "idle telemetry after the engine left",
        || matches!(read_telemetry(Some(&f.runtime)), Ok(TelemetryRead::Idle(s)) if s.current_frame == 4800 && s.master_peak_l == 0.0),
    )?;
    observer.acquire_transport_lease()?;
    Ok(())
}

fn disconnect_during_a_job_releases_the_lease_at_once() -> Result<()> {
    let f = fixture()?;
    let daemon = f.daemon()?;
    let mut raw = UnixStream::connect(&f.socket)?;
    let mut lines = BufReader::new(raw.try_clone()?);
    let mut call = move |request: &DaemonRequest| -> Result<()> {
        raw.write_all(&[serde_json::to_vec(request)?, b"\n".to_vec()].concat())?;
        Ok(())
    };
    call(&DaemonRequest::AcquireEditLease { client_id: 77 })?;
    let mut granted = String::new();
    lines.read_line(&mut granted)?;
    ensure!(granted.contains("LeaseGranted"), "{granted}");
    // Start a 3 s job, then go away without waiting for it.
    call(&DaemonRequest::ScanPlugins {
        search_dirs: vec!["slow".into()],
    })?;
    thread::sleep(Duration::from_millis(100));
    let started = Instant::now();
    drop(lines);
    drop(call);
    wait_until("lease release", || daemon.lease_holders().0.is_none())?;
    ensure!(
        started.elapsed() < Duration::from_secs(2),
        "lease held until the job finished ({:?})",
        started.elapsed()
    );
    Session::connect(&f.root, f.config())?.acquire_edit_lease()?;
    Ok(())
}

// A synthetic engine. Write a frame immediately, print unrelated plugin-like
// stdout, then obey one command or deliberately stop reading the socket.
fn echo_engine() -> Result<()> {
    let (epoch, mut channel) = worker_channel()?;
    println!("unrelated plugin output");
    channel.write_all(&epoch.generation.to_le_bytes())?;
    let mut command = [0];
    channel.read_exact(&mut command)?;
    if command == [0] {
        std::process::exit(9);
    }
    channel.write_all(&std::process::id().to_le_bytes())?;
    thread::sleep(Duration::from_secs(30));
    Ok(())
}

fn live_command(worker: &LiveProcess, command: u8) -> Result<UnixStream> {
    let mut channel = worker.stream().try_clone()?;
    channel.set_read_timeout(Some(Duration::from_secs(3)))?;
    let mut generation = [0; 8];
    channel.read_exact(&mut generation)?;
    assert_eq!(u64::from_le_bytes(generation), worker.epoch().generation);
    channel.write_all(&[command])?;
    Ok(channel)
}

fn hang_and_stop(mut worker: LiveProcess) -> Result<()> {
    let mut channel = live_command(&worker, 1)?;
    let mut pid = [0; 4];
    channel.read_exact(&mut pid)?;
    let pid = u32::from_le_bytes(pid) as libc::pid_t;
    let start = Instant::now();
    worker.shutdown();
    worker.shutdown();
    assert!(start.elapsed() < Duration::from_secs(2));
    assert_eq!(channel.read(&mut [0])?, 0);
    wait_until("live worker reaped", || {
        // SAFETY: signal zero only checks whether this process still exists.
        unsafe {
            libc::kill(pid, 0) == -1
                && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        }
    })
}

fn detached_live() -> Result<()> {
    let host = std::env::current_exe()?;
    let worker = LiveProcess::start(None, &host)?;
    let mut channel = live_command(&worker, 0)?;
    assert_eq!(channel.read(&mut [0])?, 0);
    let next = LiveProcess::start(None, &host)?;
    assert_ne!(worker.epoch().generation, next.epoch().generation);
    hang_and_stop(next)?;
    ensure!(LiveProcess::start(None, Path::new("/bin/false")).is_err());
    Ok(())
}

fn attached_live() -> Result<()> {
    let f = fixture()?;
    // Give the real daemon an isolated sibling without duplicating build
    // artifacts or providing any client-side executable override.
    let binary = Path::new(env!("CARGO_BIN_EXE_mz-daemon"));
    let dir = tempfile::tempdir_in(binary.parent().unwrap())?;
    let daemon = dir.path().join("mz-daemon");
    fs::hard_link(binary, &daemon)?;
    std::os::unix::fs::symlink(std::env::current_exe()?, dir.path().join("mz"))?;
    let mut server = Reaper(Command::new(&daemon).arg(&f.root).arg(&f.socket).spawn()?);
    wait_until("live daemon", || {
        probe(&f.socket, Duration::from_secs(1))
            .ok()
            .flatten()
            .is_some()
    })?;
    let connect = || Session::connect(&f.root, f.config());
    let mut stale = connect()?;
    let lease = stale.acquire_transport_lease()?;
    expect_code(
        stale.request(&DaemonRequest::LaunchLive {
            client_id: stale.client_id(),
            lease_epoch: lease.epoch + 1,
        }),
        ErrorCode::StaleLeaseEpoch,
    )?;
    let mut owner = connect()?;
    wait_until("stale lease released", || {
        owner.acquire_transport_lease().is_ok()
    })?;
    let id = owner.client_id();
    let worker = LiveProcess::start(Some(owner), Path::new("/bin/false"))?;
    assert_eq!(worker.epoch().client_id, id);
    let mut contender = connect()?;
    expect_code(contender.acquire_transport_lease(), ErrorCode::LeaseHeld)?;
    hang_and_stop(worker)?;
    wait_until("live lease released", || {
        contender.acquire_transport_lease().is_ok()
    })?;
    let worker = LiveProcess::start(Some(contender), Path::new("/bin/false"))?;
    let mut channel = live_command(&worker, 1)?;
    channel.read_exact(&mut [0; 4])?;
    server.0.kill()?;
    server.0.wait()?;
    #[cfg(target_os = "linux")]
    assert_eq!(channel.read(&mut [0])?, 0, "worker survived daemon death");
    Ok(())
}

fn embedded_listener_handoff() -> Result<()> {
    // This process is both the embedded server and its trusted sibling.
    let test = std::env::current_exe()?;
    let bin = tempfile::tempdir_in(test.parent().unwrap())?;
    let host = bin.path().join("mz");
    fs::hard_link(test, &host)?;
    ensure!(
        Command::new(host)
            .arg("--embedded-handoff")
            .status()?
            .success()
    );
    Ok(())
}

fn embedded_handoff() -> Result<()> {
    for background in [false, true] {
        let f = fixture()?;
        let pool = SupervisedWorkerPool::new("/bin/false", vec![], Duration::from_secs(1));
        let server = DaemonServer::bind(&f.root, &f.socket, pool)?;
        let (direct, handle) = if background {
            (None, Some(server.spawn()?))
        } else {
            (Some(server), None)
        };
        let connect = || -> Result<Session> {
            if let Some(server) = &direct {
                // A direct server needs one explicit accept for each Hello.
                thread::scope(|scope| {
                    let session = scope.spawn(|| Session::connect(&f.root, f.config()));
                    server.serve_connection()?;
                    Ok(session.join().unwrap()?)
                })
            } else {
                Ok(Session::connect(&f.root, f.config())?)
            }
        };
        let mut old = connect()?;
        old.acquire_edit_lease()?;
        let change = f.param_change(0)?;
        let worker = LiveProcess::start(Some(connect()?), Path::new("/bin/false"))?;
        let mut stream = live_command(&worker, 1)?;
        let mut pid = [0; 4];
        stream.read_exact(&mut pid)?;
        let pid = u32::from_le_bytes(pid) as libc::pid_t;

        drop((direct, handle));
        // The old engine must already have been reaped before a new listener
        // can grant transport. Neither old client has closed its socket.
        // SAFETY: signal zero checks existence without delivering a signal.
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
        assert_eq!(stream.read(&mut [0])?, 0);
        let replacement = f.daemon()?;
        let mut current = Session::connect(&f.root, f.config())?;
        current.acquire_edit_lease()?;
        current.acquire_transport_lease()?;
        expect_code(old.acquire_transport_lease(), ErrorCode::ShuttingDown)?;
        expect_code(old.stage_change(&change), ErrorCode::ShuttingDown)?;
        assert_eq!(
            replacement.lease_holders(),
            (Some(current.client_id()), Some(current.client_id()))
        );
        assert_eq!(current.stage_change(&change)?, Fenced::Applied(()));
    }
    Ok(())
}
