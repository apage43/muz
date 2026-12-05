//! `sampler.sfz` options reach the device: the release and attack overrides a looped program
//! needs, and the device pan.
#![allow(non_snake_case)]

mod S_eval_common;

use S_eval_common::*;

#[test]
fn W_kernels_sampler_sfz_takes_release_attack_and_pan() {
    let named = "let d = sampler.sfz(\"solo.sfz\", release_s = 0.08s, attack_ms = 3ms, pan = -0.5)";
    assert_eq!(param(named, "release_s"), 0.08);
    assert_eq!(param(named, "attack_ms"), 3.0);
    assert_eq!(param(named, "pan"), -0.5);
    let record =
        "let d = sampler.sfz(\"solo.sfz\", { release_s: 80ms, attack_ms: 0.004s, max_voices: 8 })";
    assert!((param(record, "release_s") - 0.08).abs() < 1e-6);
    assert!((param(record, "attack_ms") - 4.0).abs() < 1e-4);
    // Unset, the program keeps its own envelope (negative means "keep").
    assert_eq!(
        param("let d = sampler.sfz(\"solo.sfz\")", "release_s"),
        -1.0
    );
    assert_eq!(
        param("let d = sampler.sfz(\"solo.sfz\")", "attack_ms"),
        -1.0
    );
    // A release written in the wrong dimension is an error, not a raw number.
    assert_eq!(
        code("let d = sampler.sfz(\"solo.sfz\", release_s = 3dB)"),
        "E0346"
    );
}
