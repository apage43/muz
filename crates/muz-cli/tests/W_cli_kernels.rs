//! Static `mz check` builds every device: a missing external asset is a
//! warning, any other device that cannot be built an error, each pointing at
//! the declaration it came from.

#![allow(non_snake_case)]

mod W_cli_common;

use W_cli_common::{Project, count};

fn piece_with(track: &str) -> String {
    format!(
        "piece kern\nmeter 4/4\ntempo 120bpm\nform a:1\n\n\
         part lead in a : Poly {{\n  score {{\n    | c4:q e4:q g4:q c5:q |\n  }}\n}}\n\n\
         {track}\n"
    )
}

#[test]
fn a_missing_external_asset_is_a_warning_at_the_instrument() {
    let p = Project::new();
    let track = "track t = lead -> sampler.sfz(\"/nonexistent/pack/missing.sfz\") -> master @ 0dB";
    p.write("kern.mz", &piece_with(track));
    let run = p.mz(&["check", "kern.mz"]);
    assert!(run.ok, "{}", run.all());
    assert_eq!(count(&run.stdout, "warning[W0350]"), 1, "{}", run.all());
    assert!(run.stdout.contains("/nonexistent/pack/missing.sfz"));
    let col = track.find("sampler.sfz").unwrap() + 1;
    assert!(
        run.stdout.contains(&format!("  --> kern.mz:12:{col}")),
        "{}",
        run.stdout
    );
    assert!(run.stdout.contains("ok: kern"));

    let json = p.mz(&["check", "--json", "kern.mz"]);
    assert!(json.ok);
    let rows: Vec<serde_json::Value> = serde_json::from_str(&json.stdout).unwrap();
    let row = rows
        .iter()
        .find(|r| r["gate_id"] == "compile.W0350")
        .expect(&json.stdout);
    assert_eq!(row["severity"], "Warn");
    assert_eq!(row["status"], "Unverified");
}

#[test]
fn an_unreadable_asset_is_an_error_at_the_insert() {
    let p = Project::new();
    p.write("ir.wav", "this is not a wav file");
    let track = "track t = lead -> synth.studio()\n  -> [fx(\"fx.convolution\", { ir: \"ir.wav\" })] -> master @ 0dB";
    p.write("kern.mz", &piece_with(track));
    let run = p.mz(&["check", "kern.mz"]);
    assert!(!run.ok, "{}", run.all());
    assert!(run.stdout.contains("error[E0500]"), "{}", run.all());
    assert!(run.stdout.contains("fx.convolution"), "{}", run.stdout);
    // The insert expression on the second line of the declaration.
    assert!(run.stdout.contains("  --> kern.mz:13:7"), "{}", run.stdout);
    assert!(!run.stdout.contains("ok: kern"));

    let json = p.mz(&["check", "--json", "kern.mz"]);
    assert!(!json.ok);
    let rows: Vec<serde_json::Value> = serde_json::from_str(&json.stdout).unwrap();
    let row = rows
        .iter()
        .find(|r| r["gate_id"] == "compile.E0500")
        .expect(&json.stdout);
    assert_eq!(row["severity"], "Fail");
}

/// An impulse response beside the piece, named relative to it, is found
/// when the piece itself is named relative to the working directory (it
/// was read as a pack path and reported missing).
#[test]
fn a_project_relative_asset_is_found_from_a_relative_piece_path() {
    let p = Project::new();
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: 48_000,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut w = hound::WavWriter::create(p.path("ir.wav"), spec).unwrap();
    for i in 0..64 {
        let v = if i == 0 { 1.0_f32 } else { 0.0 };
        w.write_sample(v).unwrap();
        w.write_sample(v).unwrap();
    }
    w.finalize().unwrap();
    let track = "track t = lead -> synth.studio()\n  -> [fx(\"fx.convolution\", { ir: \"ir.wav\" })] -> master @ 0dB";
    p.write("kern.mz", &piece_with(track));
    let run = p.mz(&["check", "kern.mz"]);
    assert!(run.ok, "{}", run.all());
    assert!(!run.all().contains("W0350"), "{}", run.all());
    let render = p.mz(&["render", "kern.mz", "-o", "out.wav"]);
    assert!(render.ok, "{}", render.all());
}

#[test]
fn buildable_devices_add_nothing() {
    let p = Project::new();
    let track = "track t = lead -> synth.studio() -> [eq(), comp()] -> master @ 0dB";
    p.write("kern.mz", &piece_with(track));
    let run = p.mz(&["check", "kern.mz"]);
    assert!(run.ok, "{}", run.all());
    assert!(!run.all().contains("E0500") && !run.all().contains("W0350"));
}

/// A device made by a helper function, among other inserts, is located at
/// its own insert expression, not at the whole declaration.
#[test]
fn a_failing_insert_from_a_helper_points_at_its_insert() {
    let p = Project::new();
    p.write("ir.wav", "this is not a wav file");
    let track = "fn hall() = fx(\"fx.convolution\", { ir: \"ir.wav\" })\n\
                 track t = lead -> synth.studio() -> [eq(), hall(), comp()] -> master @ 0dB";
    p.write("kern.mz", &piece_with(track));
    let run = p.mz(&["check", "kern.mz"]);
    assert!(!run.ok, "{}", run.all());
    let line = track.lines().nth(1).unwrap();
    let col = line.find("hall()").unwrap() + 1;
    assert!(
        run.stdout.contains(&format!("  --> kern.mz:13:{col}")),
        "{}",
        run.stdout
    );
    let pad = " ".repeat(col - 1);
    assert!(
        run.stdout
            .lines()
            .any(|l| l.trim_end() == format!("   | {pad}^^^^^^")),
        "{}",
        run.stdout
    );
}
