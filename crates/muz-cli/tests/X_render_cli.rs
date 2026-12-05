//! `mz render`, `mz stems` and `mz check` with external plugins that are
//! missing or crash, render failures, explicit vocal fallback and `stem_null`
//! references of the wrong length. Each runs the `mz` binary in-process
//! (`--no-daemon`) with every XDG directory inside a temporary project.

#![allow(non_snake_case)]

mod W_cli_common;

use W_cli_common::{Project, count, piece};
use std::path::Path;
use std::process::{Command, Output};

/// Runs `mz <args>` from the project directory with `env` set.
fn mz_with(p: &Project, args: &[&str], env: &[(&str, &str)]) -> Output {
    let xdg = |sub: &str| p.dir.path().join(".xdg").join(sub);
    let mut command = Command::new(env!("CARGO_BIN_EXE_mz"));
    command
        .args(args)
        .current_dir(p.dir.path())
        .env("XDG_CACHE_HOME", xdg("cache"))
        .env("XDG_DATA_HOME", xdg("data"))
        .env("XDG_CONFIG_HOME", xdg("config"))
        .env("XDG_RUNTIME_DIR", xdg("run"))
        .env_remove("MZ_PROFILE")
        .env_remove("MZ_VOCAL_BACKEND")
        .env_remove("MZ_VOCAL_CONFIG");
    for (name, value) in env {
        command.env(name, value);
    }
    command.output().expect("run mz")
}

fn text(out: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn plugin_piece(reference: &str) -> String {
    format!(
        "piece plug\nmeter 4/4\ntempo 120bpm\nform a:1\n\n\
         part p in a : Mono {{\n  score {{\n    | c4:h e4:h |\n  }}\n}}\n\n\
         track u = p -> plugin(\"{reference}\") -> master\n"
    )
}

#[test]
fn X_render_a_missing_plugin_warns_at_check_and_fails_the_render() {
    let p = Project::new();
    p.write("plug.mz", &plugin_piece("x_render_no_such_plugin_alias"));

    let check = p.mz(&["check", "plug.mz"]);
    assert!(check.ok, "{}", check.all());
    assert_eq!(count(&check.stdout, "warning[W0350]"), 1, "{}", check.all());
    assert!(
        check.stdout.contains("x_render_no_such_plugin_alias"),
        "{}",
        check.all()
    );
    assert!(
        check.stdout.contains("  --> plug.mz:12:16"),
        "{}",
        check.all()
    );

    for args in [
        vec!["render", "plug.mz", "--no-daemon", "-o", "plug.wav"],
        vec!["stems", "plug.mz", "--no-daemon", "-o", "stems"],
        vec!["check", "--audio", "plug.mz", "--no-daemon"],
    ] {
        let run = p.mz(&args);
        assert!(!run.ok, "{args:?} must fail:\n{}", run.all());
        assert_eq!(
            count(&run.stderr, "error[E0532]"),
            1,
            "{args:?}: {}",
            run.all()
        );
        assert!(!run.all().contains("W0360"), "{args:?}: {}", run.all());
        assert!(!run.all().contains("built-in synth"), "{}", run.all());
    }
    assert!(!p.path("plug.wav").exists());
}

/// A CLAP module whose entry point writes through a null pointer.
fn build_crashing_clap(dir: &Path) -> std::path::PathBuf {
    let source = dir.join("crash.c");
    std::fs::write(
        &source,
        r#"#include <stdbool.h>
#include <stdint.h>
typedef struct { uint32_t major, minor, revision; } clap_version_t;
static bool init(const char *p) { (void)p; *(volatile int *)0 = 1; return false; }
static void deinit(void) {}
static const void *get_factory(const char *id) { (void)id; return 0; }
__attribute__((visibility("default"))) const struct {
  clap_version_t v; bool (*init)(const char *); void (*deinit)(void); const void *(*gf)(const char *);
} clap_entry = {{1, 2, 0}, init, deinit, get_factory};
"#,
    )
    .unwrap();
    let module = dir.join("Crash.clap");
    let status = Command::new("cc")
        .args(["-shared", "-fPIC", "-o"])
        .arg(&module)
        .arg(&source)
        .status()
        .expect("a C compiler (`cc`) builds the crashing test plugin");
    assert!(status.success(), "cc failed");
    module
}

#[test]
fn X_render_a_crashing_plugin_fails_the_render_and_mz_exits_normally() {
    let p = Project::new();
    let module = build_crashing_clap(p.dir.path());
    p.write("crash.mz", &plugin_piece(&module.to_string_lossy()));

    let out = mz_with(
        &p,
        &["render", "crash.mz", "--no-daemon", "-o", "crash.wav"],
        &[],
    );
    let (stdout, stderr) = text(&out);
    // `mz` itself reports the failure, with the render-error exit status;
    // only its plugin host process died.
    assert_eq!(out.status.code(), Some(4), "{stdout}\n{stderr}");
    assert_eq!(count(&stderr, "error[E0532]"), 1, "{stderr}");
    assert!(stderr.contains("isolated plugin host"), "{stderr}");
    assert!(
        stderr.contains("plugin host process exited unexpectedly"),
        "{stderr}"
    );
    assert!(!p.path("crash.wav").exists());
}

#[test]
fn X_render_a_render_failure_prints_its_message_once() {
    let p = Project::new();
    p.write(
        "conv.mz",
        &piece(
            "conv",
            "c4:q e4:q g4:q c5:q",
            "track t = lead -> synth.studio()\n  -> [fx(\"fx.convolution\", { ir: \"/nonexistent/ir.wav\" })] -> master @ 0dB\n",
        ),
    );
    let run = p.mz(&["render", "conv.mz", "--no-daemon", "-o", "conv.wav"]);
    assert!(!run.ok, "{}", run.all());
    assert_eq!(count(&run.stderr, "error[E0521]"), 1, "{}", run.stderr);
    assert_eq!(
        count(&run.stderr, "/nonexistent/ir.wav"),
        1,
        "{}",
        run.stderr
    );
    assert!(!run.stderr.contains("Caused by"), "{}", run.stderr);
}

#[test]
fn X_render_and_stems_warn_about_notes_that_start_after_the_render_ends() {
    let p = Project::new();
    p.write(
        "late.mz",
        "piece late\nmeter 4/4\ntempo 120bpm\nform a:1\n\n\
         part lead in a : Poly {\n  score { | c4:q e4:q g4:q c5:q | }\n  with displace(5s)\n}\n\n\
         track lead_trk = lead -> synth.studio() -> master @ -6dB\n",
    );
    // `--tail` replaces the piece's tail, so every note starts after the render.
    let short = p.mz(&[
        "render",
        "late.mz",
        "--no-daemon",
        "--tail",
        "0.1",
        "-o",
        "late.wav",
    ]);
    assert!(short.ok, "{}", short.all());
    assert_eq!(
        count(&short.stderr, "warning[W0357]"),
        1,
        "{}",
        short.stderr
    );
    // A tail long enough for every note: nothing to report.
    let long = p.mz(&[
        "render",
        "late.mz",
        "--no-daemon",
        "--tail",
        "10",
        "-o",
        "late.wav",
    ]);
    assert!(long.ok, "{}", long.all());
    assert_eq!(count(&long.stderr, "W0357"), 0, "{}", long.stderr);
    // `mz stems` renders with the piece's own tail (4.5 s by default): the
    // last note, at 6.5 s, starts after it ends.
    let stems = p.mz(&[
        "stems",
        "late.mz",
        "--no-daemon",
        "--format",
        "wav",
        "-o",
        "stems",
    ]);
    assert!(stems.ok, "{}", stems.all());
    assert_eq!(
        count(&stems.stderr, "warning[W0357]"),
        1,
        "{}",
        stems.stderr
    );
}

const VOCAL_PIECE: &str = r#"piece vocal_demo
meter 4/4
tempo 120bpm
key C major
form verse:1

part lead_vox in verse : Vocal(voice = "alto_warm", mode = Melody) {
  score {
    | c5:h e5:h |
  }
  lyrics "hold on"
}

track vocal = lead_vox -> vocal.synth() -> master @ -2.0dB
check master: lufs(-60LUFS .. 0LUFS)
"#;

/// A vocal backend command that does not exist: every phrase fails.
const BROKEN_BACKEND: (&str, &str) = ("MZ_VOCAL_BACKEND", "/nonexistent/x_render_vocal_worker");

#[test]
fn X_render_vocal_fallback_is_explicit_and_labelled() {
    let p = Project::new();
    p.write("vocal.mz", VOCAL_PIECE);

    // Without the flag a failing backend fails the render.
    let out = mz_with(
        &p,
        &["render", "vocal.mz", "--no-daemon", "-o", "v.wav"],
        &[BROKEN_BACKEND],
    );
    let (stdout, stderr) = text(&out);
    assert!(!out.status.success(), "{stdout}\n{stderr}");
    assert_eq!(count(&stderr, "error[E0522]"), 1, "{stderr}");
    assert!(!p.path("v.wav").exists());

    // With it the built-in voice sings, and the output says so.
    let out = mz_with(
        &p,
        &[
            "render",
            "vocal.mz",
            "--no-daemon",
            "--allow-vocal-fallback",
            "-o",
            "v.wav",
        ],
        &[BROKEN_BACKEND],
    );
    let (stdout, stderr) = text(&out);
    assert!(out.status.success(), "{stdout}\n{stderr}");
    assert!(stdout.contains("vocal fallback: 1 vocal part"), "{stdout}");
    assert!(stderr.contains("warning[W0364]"), "{stderr}");
    assert!(p.path("v.wav").exists());

    let out = mz_with(
        &p,
        &[
            "stems",
            "vocal.mz",
            "--no-daemon",
            "--allow-vocal-fallback",
            "-o",
            "stems",
        ],
        &[BROKEN_BACKEND],
    );
    let (stdout, stderr) = text(&out);
    assert!(out.status.success(), "{stdout}\n{stderr}");
    assert!(stdout.contains("vocal fallback: 1 vocal part"), "{stdout}");

    // An acoustic check of a fallback render says what it measured.
    let out = mz_with(
        &p,
        &["check", "--audio", "--json", "vocal.mz", "--no-daemon"],
        &[BROKEN_BACKEND],
    );
    assert!(!out.status.success(), "{:?}", text(&out));
    let out = mz_with(
        &p,
        &[
            "check",
            "--audio",
            "--json",
            "--allow-vocal-fallback",
            "vocal.mz",
            "--no-daemon",
        ],
        &[BROKEN_BACKEND],
    );
    let (stdout, stderr) = text(&out);
    assert!(out.status.success(), "{stdout}\n{stderr}");
    let rows: Vec<serde_json::Value> = serde_json::from_str(&stdout).unwrap();
    let fallback = rows
        .iter()
        .find(|r| r["gate_id"] == "render.vocal_fallback")
        .unwrap_or_else(|| panic!("no fallback row: {stdout}"));
    assert_eq!(fallback["target"], "master");
    assert_eq!(fallback["severity"], "Warn");
    assert_eq!(fallback["value"], 1.0);
}

#[test]
fn X_render_a_reference_of_another_length_is_named_as_such() {
    let p = Project::new();
    p.write(
        "nulls.mz",
        &piece(
            "nulls",
            "c4:q e4:q g4:q c5:q",
            "tail 0.5s\ncheck master: stem_null(< -60dB)\n",
        ),
    );
    let render = p.mz(&["render", "nulls.mz", "--tail", "0.1", "-o", "short.wav"]);
    assert!(render.ok, "{}", render.all());
    let run = p.mz(&["check", "--reference", "master=short.wav", "nulls.mz"]);
    assert!(!run.ok, "{}", run.all());
    assert!(
        run.all()
            .contains("the reference is 100800 frames long, but the render is 120000 frames"),
        "{}",
        run.all()
    );
    assert!(!run.all().contains("not a finite number"), "{}", run.all());
}

/// A tuning curve on `synth.studio` (which reads no tuning lane) is W0351
/// at the instrument expression in `mz check`, and again when it renders.
#[test]
fn X_render_an_expression_lane_the_instrument_ignores_is_a_warning() {
    let p = Project::new();
    p.write(
        "tun.mz",
        "piece tun\nmeter 4/4\ntempo 120bpm\nform a:1\n\n\
         let line = score { | c4:q e4:q g4:q c5:q | }\n\
         part pad in a : Poly = line.express({ tuning: [[0.0, 0.5], [1.0, 0.0]] })\n\n\
         track pad_trk = pad -> synth.studio() -> master\n",
    );
    let check = p.mz(&["check", "tun.mz"]);
    assert!(check.ok, "{}", check.all());
    assert_eq!(count(&check.stdout, "warning[W0351]"), 1, "{}", check.all());
    assert!(check.stdout.contains("`tuning`"), "{}", check.all());
    assert!(
        check.stdout.contains("  --> tun.mz:9:24"),
        "{}",
        check.all()
    );

    let render = p.mz(&["render", "tun.mz", "--no-daemon", "-o", "tun.wav"]);
    assert!(render.ok, "{}", render.all());
    assert_eq!(
        count(&render.stderr, "warning[W0351]"),
        1,
        "{}",
        render.all()
    );
}

/// `--sample-rate` renders at that rate and `--bit-depth` sets the WAV
/// sample format, for `mz render` and for the stems `mz stems` streams to
/// disk; a 16-bit file that clips says so (W0354).
#[test]
fn X_render_output_rate_and_bit_depth() {
    let p = Project::new();
    p.write(
        "two.mz",
        "piece two\nmeter 4/4\ntempo 120bpm\nform a:1\ntail 0s\n\n\
         part p in a : Poly = score { | c4:h e4:h | }\n\
         part q in a : Poly = score { | c3:w | }\n\n\
         track lead = p -> synth.studio() -> master @ -6dB\n\
         track loud = q -> synth.studio() -> master @ +30dB\n",
    );
    let spec = |name: &str| hound::WavReader::open(p.path(name)).unwrap();

    let render = p.mz(&[
        "render",
        "two.mz",
        "--no-daemon",
        "-o",
        "two.wav",
        "--sample-rate",
        "44100",
        "--bit-depth",
        "24",
    ]);
    assert!(render.ok, "{}", render.all());
    assert!(
        render.stdout.contains("@ 44100Hz 24-bit"),
        "{}",
        render.all()
    );
    let wav = spec("two.wav");
    assert_eq!(wav.spec().sample_rate, 44_100);
    assert_eq!(wav.spec().bits_per_sample, 24);
    assert_eq!(wav.spec().sample_format, hound::SampleFormat::Int);
    // One bar at 120 bpm: two seconds.
    assert_eq!(wav.duration(), 88_200);
    assert_eq!(
        count(&render.stderr, "warning[W0354]"),
        1,
        "{}",
        render.all()
    );

    let stems = p.mz(&[
        "stems",
        "two.mz",
        "--no-daemon",
        "-o",
        "stems",
        "--format",
        "wav",
        "--bit-depth",
        "16",
    ]);
    assert!(stems.ok, "{}", stems.all());
    for track in ["lead", "loud"] {
        let wav = spec(&format!("stems/{track}.wav"));
        assert_eq!(wav.spec().bits_per_sample, 16);
        assert_eq!(wav.spec().sample_rate, 48_000);
        assert_eq!(wav.duration(), 96_000);
    }
    // Only the loud stem clips.
    assert_eq!(count(&stems.stderr, "warning[W0354]"), 1, "{}", stems.all());
    assert!(stems.stderr.contains("loud.wav"), "{}", stems.all());
    let left: Vec<_> = std::fs::read_dir(p.path("stems"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(left.len(), 2, "{left:?}");

    let bad = p.mz(&["render", "two.mz", "--no-daemon", "--sample-rate", "1000"]);
    assert!(!bad.ok, "{}", bad.all());
}
