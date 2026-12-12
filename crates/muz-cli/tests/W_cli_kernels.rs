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

fn resources(p: &Project) -> serde_json::Value {
    let run = p.mz(&[
        "check",
        "--no-daemon",
        "--resources",
        "resources.json",
        "kern.mz",
    ]);
    let raw = std::fs::read_to_string(p.path("resources.json"))
        .unwrap_or_else(|_| panic!("{}", run.all()));
    for private in [
        p.dir.path().to_str().unwrap(),
        "hidden",
        "secret",
        "private.wav",
        "fake.clap",
    ] {
        assert!(!raw.contains(private), "{raw}");
    }
    serde_json::from_str(&raw).unwrap()
}

#[test]
fn resource_inputs_follow_the_program_and_decode_each_distinct_sample() {
    let p = Project::new();
    p.write(
        "kern.mz",
        &piece_with(
            r#"track t = lead -> sampler.sfz("hidden.sfz") -> master
track u = lead -> sampler.zones([{path:"private.wav",root:C4,lokey:C3,hikey:C5}]) -> master"#,
        ),
    );
    p.write("hidden.sfz", "#include \"a.inc\"\n");
    p.write("a.inc", "#include \"b.inc\"\n");
    let first = resources(&p);
    let sfz = &first["instruments"][0]["inputs"][0];
    assert_eq!(sfz["status"], "unavailable", "{first}");
    assert_eq!(sfz["failure"]["reason"], "IncludeNotFound");
    assert_eq!(sfz["failure"]["source"], 1);
    p.write("b.inc","<region> key=60 sw_last=24 sample=PRIVATE.wav\n<region> key=61 sample=zero.wav\n<region> key=62 sample=*silence\n<region> key=63 sample=missing.wav\n");
    muz_kernels::write_wav_stereo(&p.path("private.wav"), 48000, &[0.; 96], &[0.2; 96]).unwrap();
    muz_kernels::write_wav_stereo(&p.path("zero.wav"), 48000, &[0.; 96], &[0.; 96]).unwrap();
    let second = resources(&p);
    let sfz = &second["instruments"][0]["inputs"][0];
    assert_eq!(sfz["sources"].as_array().unwrap().len(), 3);
    assert_eq!(sfz["sources"][2]["kind"], "include");
    assert_eq!(sfz["switches"], serde_json::json!([24]));
    let rows = &sfz["zones"];
    assert_eq!(rows[0]["status"], "verified", "{second}");
    assert_eq!(rows[0]["source"], 2);
    assert_eq!(rows[0]["range"], serde_json::json!([60, 60, 0, 127]));
    assert_eq!(rows[1]["status"], "silent");
    assert_eq!(rows[2]["explicit"], true);
    assert_eq!(rows[3]["status"], "unavailable");
    assert_eq!(
        second["instruments"][1]["inputs"][0]["sample"],
        rows[0]["sample"]
    );
    assert_eq!(second["samples"].as_array().unwrap().len(), 3);
    p.write("b.inc", "<region> sample=*silence\n");
    let third = resources(&p);
    let new = &third["instruments"][0]["inputs"][0];
    assert_eq!(new["status"], "silent");
    assert_ne!(sfz["sources"][2]["sha256"], new["sources"][2]["sha256"]);
}

#[test]
fn inventory_fingerprints_plugin_inputs_without_loading_them() {
    let p = Project::new();
    p.write(
        "kern.mz",
        &piece_with(&format!(
            "track t = lead -> plugin(\"{}\", {{ state: \"hidden.state\" }}) -> master",
            p.path("fake.clap").display()
        )),
    );
    let missing = resources(&p);
    assert_eq!(missing["plugins"][0]["status"], "unavailable", "{missing}");
    p.write("fake.clap", "arbitrary fixture bytes");
    let absent = resources(&p);
    assert_eq!(
        absent["plugins"][0]["state"]["status"], "unavailable",
        "{absent}"
    );
    p.write("hidden.state", "secret");
    let first = resources(&p);
    let plugin = &first["plugins"][0];
    assert_eq!(plugin["hosted"], false);
    assert_eq!(plugin["status"], "verified", "{first}");
    p.write("hidden.state", "updated");
    let changed = resources(&p);
    assert_ne!(
        plugin["state"]["sha256"],
        changed["plugins"][0]["state"]["sha256"]
    );
    p.write("fake.clap", "new fixture bytes");
    assert_ne!(
        plugin["binary_sha256"],
        resources(&p)["plugins"][0]["binary_sha256"]
    );
}
