//! The desk attached to `mz-daemon` (DESIGN 22): it starts the daemon when none runs, renders
//! the saved piece in the daemon's workers (a crashing plugin ends a worker, not the desk),
//! applies under the daemon's edit lease, and recompiles through compile sessions in the
//! daemon and in the desk.
//!
//! Custom harness: this binary is also the daemon the desk starts (`--W-attach-daemon ROOT
//! SOCKET`) and that daemon's supervised worker (`--W-attach-worker`). The worker appends a
//! line to `jobs.log` in the project for every job, so a test sees that a render really ran in
//! the daemon, and aborts (like a crashing plugin) while `crash.flag` exists there. Every
//! daemon serves a socket in a temporary directory and is stopped by its test; the desks are
//! silent and open no window.
#![allow(non_snake_case)]

#[path = "W_attach_desk/offline.rs"]
mod offline;

use anyhow::{Context, Result, bail, ensure};
use muz_render::{PrepareOptions, PreparedRender, RenderRequest, VocalFallback, VocalPolicy};
use muz_workspace::{
    ClientConfig, DaemonServer, DaemonSpawn, Session, SupervisedWorkerPool, attach::compile,
};
use muzdesk::DeskState;
use muzdesk::daemon_link::{DaemonLinkConfig, daemon_render};
use muzdesk::desk_worker::{DeskCommand, DeskReply, DeskWorkerCore, RefreshCause};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU8},
    time::{Duration, Instant},
};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("plugin-host") => return offline::plugin_host(),
        Some("--W-attach-worker") => return worker(),
        Some("--W-attach-daemon") => {
            if let Err(e) = serve(Path::new(&args[1]), Path::new(&args[2])) {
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
        (
            "W_attach_desk_offline_detached_and_unsaved",
            offline::detached_and_unsaved,
        ),
        ("W_attach_desk_offline_failed_host", offline::failed_host),
        (
            "W_attach_desk_starts_the_daemon_and_renders_the_saved_piece_there",
            desk_starts_the_daemon_and_renders_the_saved_piece_there,
        ),
        (
            "W_attach_desk_survives_a_crashing_render_worker",
            desk_survives_a_crashing_render_worker,
        ),
        (
            "W_attach_desk_applies_under_the_daemon_edit_lease",
            desk_applies_under_the_daemon_edit_lease,
        ),
        (
            "W_attach_desk_and_daemon_recompile_through_compile_sessions",
            desk_and_daemon_recompile_through_compile_sessions,
        ),
        (
            "W_attach_desk_reports_a_daemon_it_cannot_use",
            desk_reports_a_daemon_it_cannot_use,
        ),
        (
            "W_attach_desk_restarts_the_daemon_and_renders_in_the_new_one",
            desk_restarts_the_daemon_and_renders_in_the_new_one,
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

fn worker() {
    if let Ok(mut log) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open("jobs.log")
    {
        let _ = writeln!(log, "job");
    }
    if Path::new("crash.flag").exists() {
        let none = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        unsafe { libc::setrlimit(libc::RLIMIT_CORE, &none) };
        eprintln!("simulated plugin crash");
        std::process::abort();
    }
    if let Err(e) = muz_workspace::worker::worker_main() {
        eprintln!("{e:#}");
        std::process::exit(2);
    }
}

fn serve(root: &Path, socket: &Path) -> Result<()> {
    let pool = SupervisedWorkerPool::new(
        std::env::current_exe()?,
        vec!["--W-attach-worker".into()],
        Duration::from_secs(120),
    );
    Ok(DaemonServer::bind(root, socket, pool)?.serve()?)
}

const PIECE: &str = r#"piece desk_attach
meter 4/4
tempo 120bpm
form main:2

part bass in main : Mono {
  score {
    | c2:w | g2:w |
  }
}

part pad in main : Poly {
  score {
    | c4:w | e4:w |
  }
}

track bass_trk = bass -> synth.studio(cutoff = 900Hz)
  -> [comp(thresh = -14dB, ratio = 2.0)] -> band @ -3.0dB
track pad_trk = pad -> synth.studio(cutoff = 1.2kHz)
  -> [comp(thresh = -10dB, ratio = 4.0)] -> band @ -6.0dB

bus band = [comp(thresh = -12dB, ratio = 3.0)] -> master @ -1.0dB
"#;

const WAIT: Duration = Duration::from_secs(120);

struct Project {
    _dir: tempfile::TempDir,
    root: PathBuf,
    piece: PathBuf,
    socket: PathBuf,
}
impl Project {
    fn new() -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("project");
        fs::create_dir(&root)?;
        let root = root.canonicalize()?;
        let piece = root.join("piece.mz");
        fs::write(&piece, PIECE)?;
        // Not created yet: attaching creates the runtime directory.
        let socket = dir.path().join("run").join("mz").join("daemon.sock");
        Ok(Self {
            _dir: dir,
            root,
            piece,
            socket,
        })
    }
    fn config(&self) -> Result<DaemonLinkConfig> {
        Ok(DaemonLinkConfig {
            socket: self.socket.clone(),
            attach: true,
            spawn: Some(DaemonSpawn {
                args: vec!["--W-attach-daemon".into()],
                ..DaemonSpawn::program(std::env::current_exe()?)
            }),
            label: "mz desk (test)".into(),
        })
    }
    fn jobs(&self) -> usize {
        fs::read_to_string(self.root.join("jobs.log")).map_or(0, |s| s.lines().count())
    }
    /// A silent desk on the piece, attached to a daemon it started.
    fn desk(&self) -> Result<(DeskState, Stop)> {
        let mut st = DeskState::load_project_dir(&self.piece, true);
        ensure!(st.error_banner.is_none(), "{:?}", st.error_banner);
        st.attach_daemon_now(self.config()?)
            .map_err(anyhow::Error::msg)?;
        let link = st.services.daemon.clone().context("attached")?;
        let pid = link
            .spawned()
            .context("no daemon ran, so the desk started one")?;
        Ok((st, Stop(pid, self.socket.clone())))
    }
}

/// Stops a daemon the desk started, and waits until its socket no longer answers.
struct Stop(u32, PathBuf);
impl Drop for Stop {
    fn drop(&mut self) {
        unsafe { libc::kill(self.0 as i32, libc::SIGTERM) };
        let give_up = Instant::now() + Duration::from_secs(5);
        while std::os::unix::net::UnixStream::connect(&self.1).is_ok() && Instant::now() < give_up {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// Drains the desk's background results until its running job has reported.
fn wait_for_job(st: &mut DeskState) -> Result<()> {
    let deadline = Instant::now() + WAIT;
    while st.active_bg_job().is_some() {
        st.poll_background_jobs();
        ensure!(
            Instant::now() < deadline,
            "the background job did not finish"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

fn knob(st: &DeskState, node_path: &str, param_id: &str) -> Result<(usize, usize)> {
    for (si, s) in st.strips.iter().enumerate() {
        if let Some(pi) = s
            .params
            .iter()
            .position(|p| p.node_path == node_path && p.param_id == param_id)
        {
            return Ok((si, pi));
        }
    }
    bail!("no knob `{param_id}` on `{node_path}`")
}

fn desk_starts_the_daemon_and_renders_the_saved_piece_there() -> Result<()> {
    let project = Project::new()?;
    let (mut st, _stop) = project.desk()?;
    ensure!(
        st.last_status.starts_with("Started mz-daemon (pid"),
        "{}",
        st.last_status
    );
    ensure!(project.socket.parent().unwrap().is_dir());

    // Render & Play renders in a daemon worker.
    st.start_render_and_play();
    wait_for_job(&mut st)?;
    ensure!(st.error_banner.is_none(), "{:?}", st.error_banner);
    ensure!(st.active_bounce_record_id().is_some(), "{}", st.last_status);
    ensure!(project.jobs() == 1, "jobs: {}", project.jobs());

    // So does a freeze, of one stem.
    st.start_freeze_track("pad_trk".into())
        .map_err(|reason| anyhow::anyhow!("{reason:?}"))?;
    wait_for_job(&mut st)?;
    ensure!(st.error_banner.is_none(), "{:?}", st.error_banner);
    ensure!(
        st.freeze_states.get("pad_trk") == Some(&muzdesk::FreezeStatus::Frozen),
        "{:?}",
        st.freeze_states
    );
    ensure!(project.jobs() == 2, "jobs: {}", project.jobs());

    // The daemon's render is the one the desk would make in-process, sample for sample, and
    // its progress reaches the desk's progress bar.
    let link = st.services.daemon.clone().context("attached")?;
    let progress = AtomicU8::new(0);
    let output = daemon_render(
        Some(&link),
        &st.document.workspace,
        &RenderRequest::full(),
        48_000,
        &AtomicBool::new(false),
        &progress,
    )
    .context("the saved piece renders in the daemon")??;
    let options = PrepareOptions {
        vocals: VocalPolicy {
            fallback: VocalFallback::AllowBuiltin,
            ..Default::default()
        },
        ..Default::default()
    };
    let local = PreparedRender::prepare(
        &st.document.workspace,
        muz_render::ensure_renderable_topology(&st.document.workspace),
        &options,
    )?
    .render(&RenderRequest::full())?;
    let bits = |s: &[f32]| s.iter().map(|x| x.to_bits()).collect::<Vec<_>>();
    ensure!(bits(&output.master.0) == bits(&local.master.0));
    ensure!(bits(&output.master.1) == bits(&local.master.1));
    ensure!(project.jobs() == 3);

    // Source that is not saved (pending edits evaluated in memory) is not the daemon's to
    // render: the desk renders it itself.
    let mut unsaved = st.document.workspace.clone();
    for (path, text) in &st.document.workspace.source.files {
        unsaved.set_source(path.clone(), format!("{text}\n// unsaved\n"));
    }
    ensure!(
        daemon_render(
            Some(&link),
            &unsaved,
            &RenderRequest::full(),
            48_000,
            &AtomicBool::new(false),
            &progress
        )
        .is_none()
    );
    Ok(())
}

fn desk_survives_a_crashing_render_worker() -> Result<()> {
    let project = Project::new()?;
    let (mut st, _stop) = project.desk()?;
    fs::write(project.root.join("crash.flag"), "")?;
    st.start_render_and_play();
    wait_for_job(&mut st)?;
    // This process is still here; the crash is reported, with the worker's last words.
    let banner = st.error_banner.clone().context("the crash is reported")?;
    ensure!(
        banner.starts_with("Render failed: error[E0545]"),
        "{banner}"
    );
    ensure!(banner.contains("worker.crashed"), "{banner}");
    ensure!(banner.contains("SIGABRT"), "{banner}");
    ensure!(banner.contains("simulated plugin crash"), "{banner}");
    ensure!(st.active_bounce_record_id().is_none());

    // The daemon carries on: the next render works.
    fs::remove_file(project.root.join("crash.flag"))?;
    st.dismiss_error();
    st.start_render_and_play();
    wait_for_job(&mut st)?;
    ensure!(st.error_banner.is_none(), "{:?}", st.error_banner);
    ensure!(st.active_bounce_record_id().is_some());
    ensure!(project.jobs() == 2, "jobs: {}", project.jobs());
    Ok(())
}

fn desk_applies_under_the_daemon_edit_lease() -> Result<()> {
    let project = Project::new()?;
    let (mut st, _stop) = project.desk()?;
    let (si, pi) = knob(&st, "band.comp", "ratio")?;
    st.set_strip_param_norm(si, pi, 0.8, true);
    ensure!(st.wait_for_desk_worker(WAIT));
    ensure!(st.edits.changes.len() == 1, "{:?}", st.error_banner);

    // While another client holds the edit lease, the desk's apply is refused, naming it.
    let mut other = Session::connect(
        &project.root,
        ClientConfig {
            label: Some("mz apply (pid 1)".into()),
            ..ClientConfig::new(&project.socket)
        },
    )?;
    other.acquire_edit_lease()?;
    st.apply_change_card(0).map_err(anyhow::Error::msg)?;
    ensure!(st.wait_for_desk_worker(WAIT));
    let banner = st.error_banner.clone().context("the refusal is reported")?;
    ensure!(
        banner.contains("fence.active_agent_lease") && banner.contains("mz apply (pid 1)"),
        "{banner}"
    );
    ensure!(st.edits.changes.len() == 1, "the edit stays pending");
    ensure!(fs::read_to_string(&project.piece)? == PIECE);

    // Once it lets go, the desk applies through the daemon and gives the lease back.
    other.release_edit_lease()?;
    st.dismiss_error();
    st.apply_change_card(0).map_err(anyhow::Error::msg)?;
    ensure!(st.wait_for_desk_worker(WAIT));
    ensure!(st.error_banner.is_none(), "{:?}", st.error_banner);
    ensure!(st.edits.changes.is_empty());
    ensure!(
        st.document.revision == 1,
        "revision {}",
        st.document.revision
    );
    ensure!(fs::read_to_string(&project.piece)? != PIECE);
    other.acquire_edit_lease()?;
    other.release_edit_lease()?;

    // A desk told not to attach still refuses to apply around the daemon's lease.
    let mut detached = DeskState::load_project_dir(&project.piece, true);
    detached
        .attach_daemon_now(project.config()?.detached())
        .map_err(anyhow::Error::msg)?;
    ensure!(detached.services.daemon.is_none());
    let (si, pi) = knob(&detached, "pad_trk.comp", "ratio")?;
    detached.set_strip_param_norm(si, pi, 0.7, true);
    ensure!(detached.wait_for_desk_worker(WAIT));
    ensure!(
        detached.edits.changes.len() == 1,
        "{:?}",
        detached.error_banner
    );
    detached.apply_change_card(0).map_err(anyhow::Error::msg)?;
    ensure!(detached.wait_for_desk_worker(WAIT));
    let banner = detached.error_banner.clone().context("refused")?;
    ensure!(banner.contains("error[E0542]"), "{banner}");
    Ok(())
}

fn desk_and_daemon_recompile_through_compile_sessions() -> Result<()> {
    let project = Project::new()?;
    let (st, _stop) = project.desk()?;

    // Through the daemon: a whitespace-only edit recomputes nothing.
    let link = st.services.daemon.clone().context("attached")?;
    let mut session = link.session()?;
    ensure!(compile(&mut session, &project.piece)?.ok);
    fs::write(&project.piece, format!("\n\n// a comment\n{PIECE}\n\n"))?;
    let warm = compile(&mut session, &project.piece)?;
    ensure!(warm.ok, "{warm:?}");
    ensure!(warm.recompiled.reparsed_files.len() == 1, "{warm:?}");
    ensure!(warm.recompiled.recomputed_nothing(), "{warm:?}");

    // In the desk: the worker recompiles through the session it shares with the watcher.
    let mut core = DeskWorkerCore::new(
        Some(project.root.clone()),
        Some(project.piece.clone()),
        None,
        None,
    )
    .with_compile_session(st.services.compile_session.clone());
    let refreshed = core.execute(
        DeskCommand::RefreshSource {
            cause: RefreshCause::AppliedElsewhere,
        },
        &mut |_| {},
    );
    ensure!(
        matches!(refreshed.as_slice(), [DeskReply::SourceRefreshed { .. }]),
        "{refreshed:?}"
    );
    fs::write(&project.piece, format!("{PIECE}\n// another comment\n"))?;
    let refreshed = core.execute(
        DeskCommand::RefreshSource {
            cause: RefreshCause::AppliedElsewhere,
        },
        &mut |_| {},
    );
    ensure!(
        matches!(refreshed.as_slice(), [DeskReply::SourceRefreshed { .. }]),
        "{refreshed:?}"
    );
    let report = st
        .services
        .compile_session
        .lock()
        .unwrap()
        .last_report()
        .clone();
    ensure!(report.reparsed_files.len() == 1, "{report:?}");
    ensure!(report.analysis_recomputed.is_empty(), "{report:?}");
    ensure!(report.patches_recomputed.is_empty(), "{report:?}");
    ensure!(report.part_bodies_recomputed.is_empty(), "{report:?}");
    Ok(())
}

fn desk_reports_a_daemon_it_cannot_use() -> Result<()> {
    let project = Project::new()?;
    let (_st, _stop) = project.desk()?;

    // The socket's daemon serves another project: the desk stays in-process and says why.
    let other = Project::new()?;
    let mut st = DeskState::load_project_dir(&other.piece, true);
    let config = DaemonLinkConfig {
        socket: project.socket.clone(),
        ..other.config()?
    };
    let refused = st.attach_daemon_now(config).unwrap_err();
    ensure!(refused.contains("error[E0541]"), "{refused}");
    ensure!(st.services.daemon.is_none());
    ensure!(
        st.last_status
            .starts_with("Daemon unavailable. Offline plugins use separate hosts. error[E0541]"),
        "{}",
        st.last_status
    );
    ensure!(st.error_banner.is_none(), "a status, not an error banner");

    // A daemon program that cannot start is reported the same way.
    let mut st = DeskState::load_project_dir(&other.piece, true);
    let config = DaemonLinkConfig {
        spawn: Some(DaemonSpawn::program("/nonexistent/mz-daemon")),
        ..other.config()?
    };
    let refused = st.attach_daemon_now(config).unwrap_err();
    ensure!(refused.contains("error[E0548]"), "{refused}");
    ensure!(st.services.daemon.is_none());
    Ok(())
}

fn desk_restarts_the_daemon_and_renders_in_the_new_one() -> Result<()> {
    let project = Project::new()?;
    let (mut st, _old) = project.desk()?;
    let old_pid = st.services.daemon.as_ref().and_then(|d| d.spawned());
    ensure!(st.can_restart_daemon());

    st.restart_daemon();
    ensure!(st.daemon_restarting());
    ensure!(
        st.services.daemon.is_none(),
        "the old link is dropped at once"
    );
    let deadline = Instant::now() + WAIT;
    while st.daemon_restarting() {
        st.poll_background_jobs();
        ensure!(Instant::now() < deadline, "the restart did not finish");
        std::thread::sleep(Duration::from_millis(5));
    }
    let link = st.services.daemon.clone().context("attached again")?;
    let new_pid = link.spawned().context("the desk started the new daemon")?;
    let _new = Stop(new_pid, project.socket.clone());
    ensure!(Some(new_pid) != old_pid, "{new_pid} {old_pid:?}");
    ensure!(
        !Path::new(&format!("/proc/{}", old_pid.unwrap_or_default())).exists()
            || fs::read_to_string(format!("/proc/{}/stat", old_pid.unwrap_or_default()))
                .is_ok_and(|stat| stat.contains(") Z ")),
        "the old daemon is gone"
    );
    ensure!(
        st.last_status.starts_with("Started mz-daemon (pid"),
        "{}",
        st.last_status
    );

    // The new daemon renders the piece.
    let before = project.jobs();
    st.start_render_and_play();
    wait_for_job(&mut st)?;
    ensure!(st.error_banner.is_none(), "{:?}", st.error_banner);
    ensure!(project.jobs() == before + 1, "jobs: {}", project.jobs());
    Ok(())
}
