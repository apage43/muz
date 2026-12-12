//! `mz check --reference TARGET=WAV` supplies the signal `stem_null` rules
//! compare against.

#![allow(non_snake_case)]

mod W_cli_common;

use W_cli_common::{Project, piece};

fn stem_null_piece() -> String {
    piece(
        "nulls",
        "c4:q e4:q g4:q c5:q",
        "check master: stem_null(< -60dB)\ncheck lead_trk: stem_null(< -60dB)\n",
    )
}

#[test]
fn a_reference_is_compared_and_a_missing_one_says_how_to_give_it() {
    let p = Project::new();
    p.write("nulls.mz", &stem_null_piece());
    let render = p.mz(&["render", "nulls.mz", "-o", "ref.wav"]);
    assert!(render.ok, "{}", render.all());

    let run = p.mz(&["check", "--reference", "master=ref.wav", "nulls.mz"]);
    assert!(run.ok, "{}", run.all());
    let row = |target: &str| {
        run.stdout
            .lines()
            .find(|l| l.contains(&format!("| {target} | stem_null |")))
            .unwrap_or_else(|| panic!("no {target} row:\n{}", run.stdout))
            .to_owned()
    };
    assert!(row("master").starts_with("| PASS |"), "{}", run.stdout);
    // No reference for the track: a warning naming the flag, with no value.
    assert!(
        row("lead_trk").starts_with("| UNVERIFIED | lead_trk | stem_null | - |"),
        "{}",
        run.stdout
    );
    assert!(run.stdout.contains("`--reference <target>=<file.wav>`"));

    // A different recording does not null.
    p.write(
        "other.mz",
        &piece("other", "d4:h f4:h", "check master: stem_null(< -60dB)\n"),
    );
    let render = p.mz(&["render", "other.mz", "-o", "other.wav"]);
    assert!(render.ok);
    let run = p.mz(&["check", "--reference", "master=other.wav", "nulls.mz"]);
    assert!(!run.ok, "{}", run.all());
}

#[test]
fn a_reference_that_no_rule_reads_is_an_error() {
    let p = Project::new();
    p.write("nulls.mz", &stem_null_piece());
    let render = p.mz(&["render", "nulls.mz", "-o", "ref.wav"]);
    assert!(render.ok, "{}", render.all());
    for args in [
        vec!["check", "--reference", "nobody=ref.wav", "nulls.mz"],
        vec!["check", "--reference", "master", "nulls.mz"],
        vec!["check", "--reference", "master=missing.wav", "nulls.mz"],
        vec![
            "check",
            "--reference",
            "master=ref.wav",
            "--reference",
            "master=ref.wav",
            "nulls.mz",
        ],
    ] {
        let run = p.mz(&args);
        assert!(!run.ok, "{args:?} passed:\n{}", run.all());
        assert!(run.stderr.contains("reference"), "{args:?}: {}", run.stderr);
    }
}

#[test]
fn a_reference_at_another_sample_rate_or_with_many_channels_is_an_error() {
    let p = Project::new();
    p.write("nulls.mz", &stem_null_piece());
    let write = |name: &str, channels: u16, sample_rate: u32| {
        let spec = hound::WavSpec {
            channels,
            sample_rate,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::create(p.path(name), spec).unwrap();
        for _ in 0..(64 * u32::from(channels)) {
            w.write_sample(0_i16).unwrap();
        }
        w.finalize().unwrap();
    };
    write("slow.wav", 2, 44_100);
    write("wide.wav", 6, 48_000);
    for (file, why) in [("slow.wav", "44100 Hz"), ("wide.wav", "6 channels")] {
        let spec = format!("master={file}");
        let run = p.mz(&["check", "--reference", &spec, "nulls.mz"]);
        assert!(!run.ok, "{file} passed:\n{}", run.all());
        assert!(run.stderr.contains(why), "{file}: {}", run.stderr);
    }
}

#[test]
fn out_of_scope_references_are_validated_without_decoding_audio() {
    let p = Project::new();
    p.write(
        "nulls.mz",
        &piece(
            "nulls",
            "c4:q e4:q g4:q c5:q",
            "check lead: stem_null(< -60dB, scope = \"a#1\")\n",
        ),
    );
    let args = ["check", "nulls.mz", "--reference", "lead=absent.wav"];
    let full = p.mz(&args);
    assert!(full.ok, "{}", full.all());
    assert!(!full.stdout.contains("stem_null"));
    let section = p.mz(&[&args[..], &["--section", "a"]].concat());
    assert!(
        !section.ok && section.all().contains("absent.wav"),
        "{}",
        section.all()
    );
    let duplicate = p.mz(&[&args[..], &["--reference", "lead=other.wav"]].concat());
    assert!(
        !duplicate.ok && duplicate.all().contains("more than once"),
        "{}",
        duplicate.all()
    );
}
