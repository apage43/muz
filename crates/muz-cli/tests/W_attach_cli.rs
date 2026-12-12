//! `mz render`, `mz stems`, `mz check --audio`, `mz devices inspect` and `mz apply` through a
//! daemon started inside the test, in a temporary runtime directory, against the same commands
//! run in-process (`--no-daemon`). Both paths go through `muz-render`, so their files and
//! reports must be identical.
//!
//! Custom harness: this binary is also the daemon's supervised worker (`--worker`). The worker
//! appends a line to `$MZ_W_ATTACH_JOB_LOG` for every job, so a test can see that a command
//! really ran in the daemon (the variable reaches the worker only because the client forwards
//! its `MZ_*` environment), aborts when `$MZ_W_ATTACH_CRASH` is set, and appends a comment to
//! the file `$MZ_W_ATTACH_TOUCH` names before it runs the job (an edit racing the render).
#![allow(non_snake_case)]

use anyhow::{Context, Result, bail, ensure};
use muz_workspace::{
    ClientConfig, DaemonHandle, DaemonServer, Session, SupervisedWorkerPool, daemon_socket_path,
};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--worker") {
        worker();
        return;
    }
    let filter = args.iter().find(|a| !a.starts_with('-'));
    type Test = (&'static str, fn() -> Result<()>);
    let tests: &[Test] = &[
        (
            "W_attach_render_through_the_daemon_matches_in_process",
            render_through_the_daemon_matches_in_process,
        ),
        (
            "W_attach_stems_and_audio_checks_through_the_daemon_match_in_process",
            stems_and_audio_checks_through_the_daemon_match_in_process,
        ),
        (
            "W_attach_daemon_flags_require_or_forbid_the_daemon",
            daemon_flags_require_or_forbid_the_daemon,
        ),
        ("W_attach_edit_lease_fences_apply", edit_lease_fences_apply),
        (
            "W_attach_devices_inspect_through_the_daemon",
            devices_inspect_through_the_daemon,
        ),
        (
            "W_attach_a_crashing_worker_leaves_the_cli_and_daemon_standing",
            a_crashing_worker_leaves_the_cli_and_daemon_standing,
        ),
        (
            "W_attach_directory_piece_from_a_subdirectory_matches_in_process",
            directory_piece_from_a_subdirectory_matches_in_process,
        ),
        (
            "W_attach_render_failures_read_the_same_through_the_daemon",
            render_failures_read_the_same_through_the_daemon,
        ),
        (
            "W_attach_an_edit_racing_a_daemon_render_is_refused",
            an_edit_racing_a_daemon_render_is_refused,
        ),
        (
            "W_attach_static_check_ignores_an_unusable_daemon",
            static_check_ignores_an_unusable_daemon,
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
    if let Some(log) = std::env::var_os("MZ_W_ATTACH_JOB_LOG") {
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log)
            .expect("job log");
        writeln!(file, "job").expect("job log");
    }
    if let Some(path) = std::env::var_os("MZ_W_ATTACH_TOUCH") {
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(path)
            .expect("touched file");
        writeln!(file, "// edited during the render").expect("touched file");
    }
    if std::env::var_os("MZ_W_ATTACH_CRASH").is_some() {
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

/// Two bars, two tracks (one through a bus), a modifier, a declared tail and acoustic rules on
/// the master and on the bus.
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

track lead_trk = lead -> synth.studio() -> [fx.gain()] -> bus_a @ -3dB
track bass_trk = bass -> synth.studio() -> master @ -8dB
bus bus_a = [fx.gain(gain_db = -2.0dB)] -> master

check master: true_peak(< -1dBTP), sub_mono_corr(35Hz, > -1), sub_mono_corr(150Hz, > -1)
check bus_a: true_peak(< 0dBTP)
"#;

struct Run {
    stdout: String,
    stderr: String,
    ok: bool,
}
impl Run {
    fn all(&self) -> String {
        format!("{}\n{}", self.stdout, self.stderr)
    }
}

struct Project {
    dir: tempfile::TempDir,
    root: PathBuf,
}
impl Project {
    fn new() -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        fs::write(root.join("p.mz"), PIECE)?;
        Ok(Self { dir, root })
    }
    fn xdg(&self, sub: &str) -> PathBuf {
        self.dir.path().join(".xdg").join(sub)
    }
    fn socket(&self) -> PathBuf {
        daemon_socket_path(Some(&self.xdg("run").join("mz")))
    }
    fn job_log(&self) -> PathBuf {
        self.root.join("jobs.log")
    }
    /// Jobs the daemon's workers have run so far.
    fn jobs(&self) -> usize {
        fs::read_to_string(self.job_log()).map_or(0, |s| s.lines().count())
    }
    /// Runs `mz <args>` in the project with every XDG directory inside it; `env` adds or
    /// overrides variables.
    fn mz(&self, args: &[&str], env: &[(&str, &Path)]) -> Result<Run> {
        self.mz_in(&self.root, args, env)
    }
    /// [`Self::mz`] with `cwd` as the working directory.
    fn mz_in(&self, cwd: &Path, args: &[&str], env: &[(&str, &Path)]) -> Result<Run> {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mz"));
        command
            .args(args)
            .current_dir(cwd)
            .env("XDG_CACHE_HOME", self.xdg("cache"))
            .env("XDG_DATA_HOME", self.xdg("data"))
            .env("XDG_CONFIG_HOME", self.xdg("config"))
            .env("XDG_RUNTIME_DIR", self.xdg("run"))
            .env("MZ_W_ATTACH_JOB_LOG", self.job_log())
            .env_remove("MZ_PROFILE")
            .env_remove("MZ_W_ATTACH_CRASH")
            .env_remove("MZ_W_ATTACH_TOUCH");
        for (name, value) in env {
            command.env(name, value);
        }
        let out = command.output().context("run mz")?;
        Ok(Run {
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            ok: out.status.success(),
        })
    }
    fn ok(&self, args: &[&str], env: &[(&str, &Path)]) -> Result<Run> {
        let run = self.mz(args, env)?;
        ensure!(run.ok, "mz {} failed:\n{}", args.join(" "), run.all());
        Ok(run)
    }
    /// A daemon serving the project on the socket `mz` looks for, with this binary as its
    /// worker.
    fn daemon(&self) -> Result<DaemonHandle> {
        let pool = SupervisedWorkerPool::new(
            std::env::current_exe()?,
            vec!["--worker".into()],
            Duration::from_secs(120),
        );
        Ok(DaemonServer::bind(&self.root, &self.socket(), pool)?.spawn()?)
    }
}

fn same_files(a: &Path, b: &Path) -> Result<()> {
    let names = |dir: &Path| -> Result<Vec<String>> {
        let mut names: Vec<String> = fs::read_dir(dir)?
            .map(|e| Ok(e?.file_name().to_string_lossy().into_owned()))
            .collect::<Result<_>>()?;
        names.sort();
        Ok(names)
    };
    let (left, right) = (names(a)?, names(b)?);
    ensure!(left == right, "{left:?} != {right:?}");
    for name in &left {
        ensure!(
            fs::read(a.join(name))? == fs::read(b.join(name))?,
            "{name} differs"
        );
    }
    Ok(())
}

fn render_through_the_daemon_matches_in_process() -> Result<()> {
    let p = Project::new()?;
    let _daemon = p.daemon()?;
    for (section, extra) in [(None, &[][..]), (Some("b#1"), &["--section", "b#1"][..])] {
        let tag = section.unwrap_or("full");
        // Separate caches, so neither run resumes from the other's checkpoints.
        let (cache_d, cache_l) = (p.xdg(&format!("d-{tag}")), p.xdg(&format!("l-{tag}")));
        let before = p.jobs();
        let d = p.ok(
            &[&["render", "p.mz", "-o", "d.wav", "--daemon"], extra].concat(),
            &[("XDG_CACHE_HOME", &cache_d)],
        )?;
        ensure!(
            p.jobs() == before + 1,
            "the render did not run in the daemon"
        );
        let l = p.ok(
            &[&["render", "p.mz", "-o", "l.wav", "--no-daemon"], extra].concat(),
            &[("XDG_CACHE_HOME", &cache_l)],
        )?;
        ensure!(p.jobs() == before + 1, "`--no-daemon` used the daemon");
        let (dw, lw) = (
            fs::read(p.root.join("d.wav"))?,
            fs::read(p.root.join("l.wav"))?,
        );
        ensure!(dw.len() > 1000 && dw == lw, "{tag}: the WAV files differ");
        ensure!(
            d.stdout.replace("d.wav", "X") == l.stdout.replace("l.wav", "X"),
            "{tag}:\n{}\n{}",
            d.stdout,
            l.stdout
        );
        ensure!(
            d.stderr == l.stderr,
            "{tag}:\n{}\n---\n{}",
            d.stderr,
            l.stderr
        );
        if section.is_some() {
            ensure!(d.stdout.contains("exact"), "{}", d.stdout);
            // The daemon's worker wrote checkpoints into the client's cache: the next exact
            // section render resumes from one, and still matches.
            let again = p.ok(
                &[&["render", "p.mz", "-o", "e.wav", "--daemon"], extra].concat(),
                &[("XDG_CACHE_HOME", &cache_d)],
            )?;
            ensure!(
                again.stdout.contains("resumed from the checkpoint"),
                "{}",
                again.stdout
            );
            ensure!(
                fs::read(p.root.join("e.wav"))? == lw,
                "resumed render differs"
            );
        }
    }
    // Without a flag, a running daemon that serves the project is used.
    let before = p.jobs();
    p.ok(&["render", "p.mz", "-o", "a.wav", "--tail", "0.1"], &[])?;
    ensure!(p.jobs() == before + 1, "a running daemon was not used");
    p.ok(
        &[
            "render",
            "p.mz",
            "-o",
            "b.wav",
            "--tail",
            "0.1",
            "--no-daemon",
        ],
        &[],
    )?;
    ensure!(fs::read(p.root.join("a.wav"))? == fs::read(p.root.join("b.wav"))?);
    // Nothing is left behind in the capture area.
    let captures = p.xdg("cache").join("mz").join("daemon-captures");
    ensure!(
        !captures.exists() || fs::read_dir(&captures)?.next().is_none(),
        "capture directories left behind"
    );
    Ok(())
}

fn stems_and_audio_checks_through_the_daemon_match_in_process() -> Result<()> {
    let p = Project::new()?;
    let _daemon = p.daemon()?;
    let before = p.jobs();
    let d = p.ok(
        &[
            "stems", "p.mz", "--buses", "--format", "wav", "-o", "sd", "--daemon",
        ],
        &[],
    )?;
    let l = p.ok(
        &[
            "stems",
            "p.mz",
            "--buses",
            "--format",
            "wav",
            "-o",
            "sl",
            "--no-daemon",
        ],
        &[],
    )?;
    ensure!(p.jobs() == before + 1);
    same_files(&p.root.join("sd"), &p.root.join("sl"))?;
    for name in ["lead_trk.wav", "bass_trk.wav", "bus_bus_a.wav"] {
        ensure!(p.root.join("sd").join(name).exists(), "no {name}");
    }
    ensure!(d.stdout.replace("sd", "X") == l.stdout.replace("sl", "X"));

    for extra in [&[][..], &["--section", "a#1"][..]] {
        let saved = p.mz(
            &[
                &[
                    "check",
                    "p.mz",
                    "--no-daemon",
                    "--save-baseline",
                    "base.json",
                ],
                extra,
            ]
            .concat(),
            &[],
        )?;
        ensure!(p.root.join("base.json").exists(), "{}", saved.all());
        for format in [&[][..], &["--json"][..]] {
            let run = |mode| {
                p.mz(
                    &[
                        &["check", "p.mz", "--baseline", "base.json", mode],
                        extra,
                        format,
                    ]
                    .concat(),
                    &[],
                )
            };
            let d = run("--daemon")?;
            let l = run("--no-daemon")?;
            ensure!(d.ok == l.ok, "{}\n---\n{}", d.all(), l.all());
            ensure!(
                d.stdout.contains("true_peak") && d.stdout.contains("bus_a"),
                "{}",
                d.all()
            );
            ensure!(d.stdout == l.stdout, "{}\n---\n{}", d.stdout, l.stdout);
            ensure!(d.stderr == l.stderr, "{}\n---\n{}", d.stderr, l.stderr);
            if format.is_empty() {
                ensure!(
                    d.stdout.contains("sub_mono_corr(35 Hz)")
                        && d.stdout.contains("sub_mono_corr(150 Hz)")
                );
            } else {
                let rows: Vec<serde_json::Value> = serde_json::from_str(&d.stdout)?;
                let correlations: Vec<_> = rows
                    .iter()
                    .filter(|r| r["gate_id"] == "sub_mono_corr")
                    .collect();
                ensure!(
                    correlations.len() == 2
                        && correlations.iter().all(|row| row["baseline_delta"] == 0.0),
                    "{}",
                    d.all()
                );
            }
        }
    }
    ensure!(p.jobs() == before + 5);
    // A static check renders nothing, so it sends the daemon no job.
    p.ok(&["check", "p.mz", "--daemon"], &[])?;
    ensure!(p.jobs() == before + 5);
    // A part rule reads the track stem while keeping the written target
    // and the reference digest. No PCM needs to cross the worker boundary.
    fs::write(
        p.root.join("p.mz"),
        format!("{PIECE}check lead: stem_null(< -120dB)\n"),
    )?;
    let run = |mode| {
        p.ok(
            &[
                "check",
                "p.mz",
                "--json",
                "--reference",
                "lead=sl/lead_trk.wav",
                mode,
            ],
            &[],
        )
    };
    let local = run("--no-daemon")?;
    let worker = run("--daemon")?;
    ensure!(
        worker.stdout == local.stdout,
        "{}\n{}",
        worker.stdout,
        local.stdout
    );
    ensure!(worker.stdout.contains("reference_sha256"));
    ensure!(p.jobs() == before + 6);
    Ok(())
}

fn daemon_flags_require_or_forbid_the_daemon() -> Result<()> {
    let p = Project::new()?;
    for args in [
        &["render", "p.mz", "--daemon"][..],
        &["stems", "p.mz", "--daemon"],
        &["check", "p.mz", "--audio", "--daemon"],
        &["devices", "inspect", "synth.studio", "--daemon"],
        &["apply", "01J00000000000000000000001", "--daemon"],
    ] {
        let run = p.mz(args, &[])?;
        ensure!(!run.ok, "{args:?} succeeded without a daemon");
        ensure!(
            run.stderr.contains("error[E0540]") && run.stderr.contains("daemon.sock"),
            "{args:?}: {}",
            run.stderr
        );
    }
    let run = p.mz(&["render", "p.mz", "--daemon", "--no-daemon"], &[])?;
    ensure!(
        !run.ok && run.stderr.contains("cannot be used with"),
        "{}",
        run.all()
    );
    // `MZ_PROFILE` measures this process: with `--daemon` it is refused, not ignored.
    let _daemon = p.daemon()?;
    let run = p.mz(
        &["render", "p.mz", "--daemon"],
        &[("MZ_PROFILE", Path::new("offline"))],
    )?;
    ensure!(
        !run.ok && run.stderr.contains("error[E0543]"),
        "{}",
        run.all()
    );
    // A daemon serving another project is not used, and `--daemon` says so.
    let other = Project::new()?;
    fs::create_dir_all(other.xdg(""))?;
    std::os::unix::fs::symlink(p.xdg("run"), other.xdg("run"))?;
    let run = other.mz(&["render", "p.mz", "--daemon"], &[])?;
    ensure!(
        !run.ok && run.stderr.contains("error[E0541]"),
        "{}",
        run.all()
    );
    other.ok(&["render", "p.mz"], &[])?;
    ensure!(other.jobs() == 0, "another project's daemon rendered");
    Ok(())
}

fn stage(p: &Project) -> Result<String> {
    let run = p.ok(
        &[
            "stage",
            "p.mz",
            "--summary",
            "s",
            "--node",
            "bass_trk",
            "--param",
            "gain_db",
            "--from",
            "-8",
            "--to",
            "-9",
        ],
        &[],
    )?;
    let ulid = run
        .stdout
        .trim()
        .strip_prefix("staged change ")
        .context("no ulid")?;
    Ok(ulid.to_owned())
}

fn edit_lease_fences_apply() -> Result<()> {
    let p = Project::new()?;
    let ulid = stage(&p)?;
    let daemon = p.daemon()?;
    // Another client (a desk) holds the edit lease.
    let mut desk = Session::connect(
        &p.root,
        ClientConfig {
            label: Some("mz desk (pid 4242)".into()),
            ..ClientConfig::new(p.socket())
        },
    )?;
    desk.acquire_edit_lease()?;
    let run = p.mz(&["apply", &ulid], &[])?;
    ensure!(!run.ok, "apply went through another client's lease");
    ensure!(
        run.stderr.contains("fence.active_agent_lease")
            && run.stderr.contains("mz desk (pid 4242)"),
        "{}",
        run.stderr
    );
    // Going around the daemon would ignore its lease.
    let run = p.mz(&["apply", &ulid, "--no-daemon"], &[])?;
    ensure!(
        !run.ok && run.stderr.contains("error[E0542]"),
        "{}",
        run.all()
    );
    ensure!(fs::read_to_string(p.root.join("p.mz"))? == PIECE);

    desk.release_edit_lease()?;
    let run = p.ok(&["apply", &ulid], &[])?;
    ensure!(
        run.stdout
            .starts_with(&format!("applied change {ulid} -> revision ")),
        "{}",
        run.stdout
    );
    ensure!(
        fs::read_to_string(p.root.join("p.mz"))? != PIECE,
        "the change was not written"
    );
    // The apply took the edit lease for itself only.
    let (edit, _) = daemon.lease_holders();
    ensure!(edit.is_none(), "apply left the edit lease held");
    Ok(())
}

fn devices_inspect_through_the_daemon() -> Result<()> {
    let p = Project::new()?;
    fs::write(p.root.join("broken.clap"), b"not a plugin")?;
    let _daemon = p.daemon()?;
    for extra in [&[][..], &["--json"][..]] {
        let d = p.ok(
            &[&["devices", "inspect", "synth.studio", "--daemon"], extra].concat(),
            &[],
        )?;
        let l = p.ok(
            &[
                &["devices", "inspect", "synth.studio", "--no-daemon"],
                extra,
            ]
            .concat(),
            &[],
        )?;
        ensure!(d.stdout == l.stdout && d.stdout.contains("synth.studio"));
    }
    // An external plugin is loaded by a worker; failures read as they do in-process.
    let before = p.jobs();
    let d = p.mz(&["devices", "inspect", "./broken.clap", "--daemon"], &[])?;
    ensure!(
        p.jobs() == before + 1,
        "the plugin was not loaded in the daemon"
    );
    let l = p.mz(&["devices", "inspect", "./broken.clap", "--no-daemon"], &[])?;
    ensure!(!d.ok && !l.ok, "{}\n{}", d.all(), l.all());
    ensure!(d.stderr == l.stderr, "{}\n---\n{}", d.stderr, l.stderr);
    let d = p.mz(&["devices", "inspect", "no_such_alias", "--daemon"], &[])?;
    let l = p.mz(&["devices", "inspect", "no_such_alias", "--no-daemon"], &[])?;
    ensure!(
        !d.ok && d.stderr == l.stderr,
        "{}\n---\n{}",
        d.stderr,
        l.stderr
    );
    Ok(())
}

fn a_crashing_worker_leaves_the_cli_and_daemon_standing() -> Result<()> {
    let p = Project::new()?;
    let daemon = p.daemon()?;
    let run = p.mz(
        &["render", "p.mz", "-o", "c.wav", "--daemon"],
        &[("MZ_W_ATTACH_CRASH", Path::new("1"))],
    )?;
    ensure!(!run.ok, "{}", run.all());
    ensure!(
        run.stderr.contains("worker.crashed") && run.stderr.contains("simulated plugin crash"),
        "{}",
        run.stderr
    );
    ensure!(!p.root.join("c.wav").exists());
    ensure!(daemon.worker_crash_count() == 1);
    // The daemon carries on with the next job.
    p.ok(&["render", "p.mz", "-o", "c.wav", "--daemon"], &[])?;
    ensure!(p.root.join("c.wav").exists());
    if p.jobs() != 2 {
        bail!("expected two jobs, saw {}", p.jobs());
    }
    Ok(())
}

/// A two-file piece (a directory target) that imports a library module.
const SPINE: &str = r#"piece dir_probe
meter 4/4
tempo 100bpm
form a:1 b:1

bus band = [fx.gain()] -> master @ -2dB
"#;
const PARTS: &str = r#"use "std/perform.mz"

part lead : Poly {
  score { | c4:q e4:q g4:h | a4:q g4~:q g4:h | }
}
track lead_trk = lead -> synth.studio() -> band @ -4dB
"#;

fn directory_piece_from_a_subdirectory_matches_in_process() -> Result<()> {
    let p = Project::new()?;
    let sub = p.root.join("sub");
    fs::create_dir(&sub)?;
    fs::write(sub.join("spine.mz"), SPINE)?;
    fs::write(sub.join("parts.mz"), PARTS)?;
    let _daemon = p.daemon()?;
    for extra in [
        &[][..],
        &["--section", "b#1", "--preview"][..],
        &["--section", "b#1"][..],
    ] {
        let before = p.jobs();
        let d = p.mz_in(
            &sub,
            &[&["render", ".", "-o", "../d.wav"], extra].concat(),
            &[],
        )?;
        ensure!(d.ok, "{}", d.all());
        ensure!(
            p.jobs() == before + 1,
            "{extra:?}: not rendered in the daemon"
        );
        let l = p.mz_in(
            &sub,
            &[&["render", ".", "-o", "../l.wav", "--no-daemon"], extra].concat(),
            &[("XDG_CACHE_HOME", &p.xdg("local"))],
        )?;
        ensure!(l.ok, "{}", l.all());
        ensure!(
            fs::read(p.root.join("d.wav"))? == fs::read(p.root.join("l.wav"))?,
            "{extra:?}: the WAV files differ"
        );
        ensure!(
            d.stdout.replace("d.wav", "X") == l.stdout.replace("l.wav", "X"),
            "{extra:?}:\n{}\n{}",
            d.stdout,
            l.stdout
        );
        if extra == ["--section", "b#1"] {
            // The worker and standalone binary have distinct executable
            // paths but the same audio build. Reuse the worker's checkpoint.
            ensure!(d.stdout.contains("rendered from the start"));
            let warm = p.mz_in(
                &sub,
                &[&["render", ".", "-o", "../warm.wav", "--no-daemon"], extra].concat(),
                &[],
            )?;
            ensure!(
                warm.ok && warm.stdout.contains("resumed from the checkpoint"),
                "{}",
                warm.all()
            );
            ensure!(fs::read(p.root.join("d.wav"))? == fs::read(p.root.join("warm.wav"))?);
        }
        ensure!(
            d.stderr == l.stderr,
            "{extra:?}:\n{}\n---\n{}",
            d.stderr,
            l.stderr
        );
    }
    Ok(())
}

fn render_failures_read_the_same_through_the_daemon() -> Result<()> {
    let p = Project::new()?;
    fs::write(
        p.root.join("missing.mz"),
        PIECE.replace(
            "track bass_trk = bass -> synth.studio()",
            "track bass_trk = bass -> sampler.sfz(\"no_such_instrument.sfz\")",
        ),
    )?;
    let _daemon = p.daemon()?;
    for args in [
        &[
            "render",
            "p.mz",
            "-o",
            "x.wav",
            "--section",
            "no_such_section",
        ][..],
        &["render", "missing.mz", "-o", "x.wav"],
        &["stems", "missing.mz", "-o", "xs"],
        &["check", "missing.mz", "--audio"],
    ] {
        let before = p.jobs();
        let d = p.mz(&[args, &["--daemon"]].concat(), &[])?;
        let l = p.mz(&[args, &["--no-daemon"]].concat(), &[])?;
        ensure!(
            !d.ok && !l.ok,
            "{args:?} should fail:\n{}\n---\n{}",
            d.all(),
            l.all()
        );
        ensure!(p.jobs() == before + 1, "{args:?}: not run in the daemon");
        ensure!(
            d.stderr == l.stderr && d.stderr.contains("error[E05"),
            "{args:?}:\n{}\n---\n{}",
            d.stderr,
            l.stderr
        );
        ensure!(
            d.stdout == l.stdout,
            "{args:?}:\n{}\n---\n{}",
            d.stdout,
            l.stdout
        );
        ensure!(!p.root.join("x.wav").exists());
    }
    Ok(())
}

fn static_check_ignores_an_unusable_daemon() -> Result<()> {
    let p = Project::new()?;
    // Something listens on the daemon socket but never answers `Hello`.
    let socket = p.socket();
    fs::create_dir_all(socket.parent().unwrap())?;
    let _listener = std::os::unix::net::UnixListener::bind(&socket)?;
    // A static check renders nothing, so the daemon does not matter to it.
    let run = p.mz(&["check", "p.mz"], &[])?;
    ensure!(run.ok, "{}", run.all());
    let run = p.mz(&["check", "p.mz", "--json"], &[])?;
    ensure!(run.ok, "{}", run.all());
    // Nor does describing a built-in device, which loads nothing.
    let run = p.mz(&["devices", "inspect", "synth.studio"], &[])?;
    ensure!(
        run.ok && run.stdout.contains("synth.studio"),
        "{}",
        run.all()
    );
    // A render in auto mode does not fall back silently: the daemon is reported.
    let run = p.mz(&["render", "p.mz", "-o", "x.wav"], &[])?;
    ensure!(
        !run.ok && run.stderr.contains("error[E0545]"),
        "{}",
        run.all()
    );
    ensure!(!p.root.join("x.wav").exists());
    // `--no-daemon` is not affected.
    p.ok(&["render", "p.mz", "-o", "x.wav", "--no-daemon"], &[])?;
    Ok(())
}

fn an_edit_racing_a_daemon_render_is_refused() -> Result<()> {
    let p = Project::new()?;
    let _daemon = p.daemon()?;
    let piece = p.root.join("p.mz");
    let run = p.mz(
        &["render", "p.mz", "-o", "r.wav", "--daemon"],
        &[("MZ_W_ATTACH_TOUCH", &piece)],
    )?;
    ensure!(p.jobs() == 1, "not rendered in the daemon");
    ensure!(
        !run.ok && run.stderr.contains("error[E0544]") && run.stderr.contains("`p.mz`"),
        "{}",
        run.all()
    );
    ensure!(
        !p.root.join("r.wav").exists(),
        "a render of other sources was written"
    );
    // The next render compiles the edited file on both sides and goes through.
    p.ok(&["render", "p.mz", "-o", "r.wav", "--daemon"], &[])?;
    ensure!(p.root.join("r.wav").exists());
    Ok(())
}
