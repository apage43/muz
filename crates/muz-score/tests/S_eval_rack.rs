//! `rack(...)` branches and modulations are validated: an unknown source, a
//! target that names no parameter of an existing branch device, a branch that
//! is not a chain of effects and arguments of the wrong unit are errors.
#![allow(non_snake_case)]

mod S_eval_common;

use S_eval_common::*;
use muz_score::eval::{EvalErrorKind, Value};
use muz_types::{ParamIdx, RackModSource};

fn rack_spec(src: &str) -> muz_types::RackSpec {
    match value(src) {
        Value::Device(d) => d
            .extra
            .as_ref()
            .and_then(|e| e.rack.clone())
            .expect("rack spec"),
        other => panic!("`{src}` should be a device, got {other:?}"),
    }
}

#[test]
fn modulation_sources_and_targets_are_validated() {
    let gain_branch = "[[fx(\"fx.gain\", { gain_db: 0dB })]]";
    let EvalErrorKind::ParameterValue { name, found, .. } = kind(&format!(
        "let r = rack({gain_branch}, mods = [{{ source: \"lfo_sin\", target: \"0.0.gain_db\" }}])"
    )) else {
        panic!("expected a bad source");
    };
    assert_eq!((name.as_str(), found.as_str()), ("source", "\"lfo_sin\""));
    for target in [
        "0.0.gain_dbb",
        "5.9.nothing",
        "0.1.gain_db",
        "gain_db",
        "x.0.gain_db",
    ] {
        let src = format!(
            "let r = rack({gain_branch}, mods = [{{ source: \"lfo_sine\", target: \"{target}\" }}])"
        );
        let EvalErrorKind::ParameterValue { name, valid, .. } = kind(&src) else {
            panic!("{target}: expected a bad target");
        };
        assert_eq!(name, "target");
        assert!(valid.contains(&"0.0.gain_db".to_owned()), "{valid:?}");
    }
    // A missing target is not parameter 0 of device 0.
    assert_eq!(
        code(&format!(
            "let r = rack({gain_branch}, mods = [{{ source: \"env\" }}])"
        )),
        "E0348"
    );
    assert_eq!(
        code(&format!(
            "let r = rack({gain_branch}, mods = [{{ target: \"0.0.gain_db\", rate_hz: 2s }}])"
        )),
        "E0346"
    );
    assert_eq!(
        code(&format!(
            "let r = rack({gain_branch}, mods = [{{ target: \"0.0.gain_db\", speed: 2 }}])"
        )),
        "E0323"
    );
}

#[test]
fn a_valid_modulation_targets_the_canonical_parameter() {
    let spec = rack_spec(
        "let r = rack([[lp(400Hz)]], mods = [{ source: \"env\", target: \"0.0.cutoff\", base: 400Hz, depth: 2kHz, attack: 5ms }])",
    );
    let m = &spec.modulations[0];
    assert_eq!(m.source, RackModSource::EnvelopeFollower);
    // The alias `cutoff` is stored as the id the kernel looks up.
    assert_eq!(m.target.param_id, "cutoff_hz");
    assert_eq!(m.target.param, ParamIdx(0));
    assert_eq!((m.base_value, m.depth, m.attack_ms), (400.0, 2000.0, 5.0));
    // The base is in the target's unit.
    assert_eq!(
        code("let r = rack([[lp(400Hz)]], mods = [{ target: \"0.0.cutoff_hz\", base: -6dB }])"),
        "E0346"
    );
    // The branch mix controls are addressed with device 65535.
    let spec = rack_spec(
        "let r = rack([[lp(400Hz)]], mods = [{ target: \"0.65535.gain_db\", base: -3dB }])",
    );
    assert_eq!(spec.modulations[0].target.param, ParamIdx(0));
}

#[test]
fn branches_must_be_chains_of_effects() {
    assert_eq!(code("let r = rack([[lp(400Hz)], 3])"), "E0327");
    assert_eq!(code("let r = rack([[lp(400Hz), \"hp\"]])"), "E0327");
    assert_eq!(
        code("let r = rack([{ devices: [lp(400Hz)], gian: -3dB }])"),
        "E0323"
    );
    assert_eq!(
        code("let r = rack([{ devices: [lp(400Hz)], gain_db: 50% }])"),
        "E0346"
    );
    assert_eq!(code("let r = rack([[synth.studio()]])"), "E0351");
    let spec = rack_spec(
        "let r = rack([[lp(400Hz), [hp(40Hz), gain(-3dB)]], { devices: [lp(1kHz)], pan: -0.5 }])",
    );
    assert_eq!(spec.branches.len(), 2);
    let paths: Vec<&str> = spec.branches[0]
        .devices
        .iter()
        .map(|d| d.path.as_str())
        .collect();
    // Nested chains are flattened with distinct positions.
    assert_eq!(paths, vec!["rack.b0.d0", "rack.b0.d1", "rack.b0.d2"]);
    assert_eq!(spec.branches[1].pan, -0.5);
}
