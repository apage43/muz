//! Focused `.mz` evaluation tests for device/sampler schema friction fixes:
//! - `sampler.zones` per-zone `pan` & `attack_ms > 500ms`
//! - `sampler.sfz` `attack_ms > 500ms`
//! - `fx.delay` fractional `ping_pong` crossfeed ratio
//! - `fx.tape` `0Hz` `wow_hz` & `flutter_hz`
//! - `fx.dynamic_eq` `detect_mode` ("band" / "broadband")
#![allow(non_snake_case)]

mod S_eval_common;

use S_eval_common::*;
use muz_score::eval::Value;

#[test]
fn sampler_zones_pan_and_extended_attack_ms_eval() {
    let src = r#"
let d = sampler.zones([
  { path: "kick.wav", key: C2, pan: -0.35 },
  { path: "hat.wav", key: F#2, pan: 0.65 }
], { attack_ms: 1200ms })
"#;
    let Value::Device(dev) = value(src) else {
        panic!("expected device value");
    };
    let zones = &dev.extra.as_ref().expect("extra").zones;
    assert_eq!(zones.len(), 2);
    assert!((zones[0].pan - (-0.35)).abs() < 1e-4);
    assert!((zones[1].pan - 0.65).abs() < 1e-4);
    assert!((param(src, "attack_ms") - 1200.0).abs() < 1e-3);
}

#[test]
fn sampler_zones_rejects_out_of_range_zone_pan() {
    let (res, err) =
        eval_src(r#"let d = sampler.zones([{ path: "kick.wav", key: C2, pan: 1.5 }])"#);
    assert!(res.is_err() && err.is_some(), "pan=1.5 should be rejected");
}

#[test]
fn sampler_sfz_accepts_extended_attack_ms() {
    let src = r#"let d = sampler.sfz("pad.sfz", { attack_ms: 1500ms })"#;
    assert!((param(src, "attack_ms") - 1500.0).abs() < 1e-3);
}

#[test]
fn fx_delay_fractional_ping_pong_and_fx_tape_zero_hz_and_dynamic_eq_detect_mode() {
    let dly_src =
        r#"let d = fx("fx.delay", { time: 0.25s, feedback: 0.3, ping_pong: 0.25, mix: 0.4 })"#;
    assert!((param(dly_src, "ping_pong") - 0.25).abs() < 1e-4);

    let dly_bool = r#"let d = fx("fx.delay", { time: 0.25s, ping_pong: true })"#;
    assert!((param(dly_bool, "ping_pong") - 1.0).abs() < 1e-4);

    let tape_src = r#"let d = fx("fx.tape", { wow_hz: 0Hz, wow_depth: 0.0, flutter_hz: 0Hz, flutter_depth: 0.0, mix: 0.5 })"#;
    assert_eq!(param(tape_src, "wow_hz"), 0.0);
    assert_eq!(param(tape_src, "flutter_hz"), 0.0);

    let deq_band =
        r#"let d = fx("fx.dynamic_eq", { frequency_hz: 3000Hz, q: 2.0, detect_mode: "band" })"#;
    assert_eq!(param(deq_band, "detect_mode"), 0.0);

    let deq_bb = r#"let d = fx("fx.dynamic_eq", { frequency_hz: 3000Hz, q: 2.0, detect_mode: "broadband" })"#;
    assert_eq!(param(deq_bb, "detect_mode"), 1.0);
}

#[test]
fn darkblack_zones_follow_sounding_pitch_across_layers() {
    let src = concat!(
        include_str!("../../../packs/karoryfer.mz"),
        "\nlet probe = darkblack_bass()\n"
    );
    let Value::Device(dev) = value(src) else {
        panic!("expected sampler")
    };
    let zones = &dev.extra.as_ref().unwrap().zones;
    assert_eq!(zones.len(), 40);
    // The sample names use B1 for the low B at 30.87 Hz (MIDI 23).
    for (i, name) in ["b1", "d2", "f2", "ab2", "b2", "d3", "f3", "ab3", "b3", "d4"]
        .iter()
        .enumerate()
    {
        let root = 23 + 3 * i as u8;
        let prefix = format!("darkblack_{name}_");
        let layers: Vec<_> = zones.iter().filter(|z| z.path.contains(&prefix)).collect();
        assert_eq!(layers.len(), 4);
        for z in layers {
            assert_eq!(z.root_midi, f64::from(root));
            assert_eq!(z.lokey, if i == 0 { 12 } else { root - 1 });
            assert_eq!(z.hikey, if i == 9 { 60 } else { root + 1 });
        }
    }
}
