//! `automate <track>.<name>.<param>` reaches a device inside an `fx.rack`:
//! the segment targets the rack node with the rack's flattened index.
#![allow(non_snake_case)]

use muz_score::compile_source_str;
use muz_types::devices::param::{fx_drive, fx_lp};
use muz_types::{ParamIdx, RackSpec};

fn piece(automation: &str) -> String {
    format!(
        r#"piece split_band
tempo 120bpm
meter 4/4
form main:2
part bass = score {{ | C2:w | C2:w | }}
track bass = bass -> synth.studio() -> [
  rack([
    [fx("fx.lp", {{ cutoff_hz: 200Hz }})],
    [fx("fx.gain", {{ gain_db: 0dB }}), fx("fx.drive", {{ id: "grit", drive: 4.0 }})]
  ], mix = 1.0)
] -> master @ 0dB
{automation}
"#
    )
}

#[test]
fn X_kernels_a_device_inside_a_rack_is_an_automation_target() {
    let ws = compile_source_str(
        "split.mz",
        &piece("automate bass.grit.drive in main: 2.0 -> 8.0 linear"),
    )
    .unwrap_or_else(|errs| panic!("{errs:?}"));
    let rack = ws
        .topology
        .devices
        .iter()
        .find(|d| d.spec.type_id == "fx.rack")
        .unwrap();
    let spec = rack.extra.as_ref().unwrap().rack.as_ref().unwrap();
    assert_eq!(spec.branches[1].devices[1].path, "grit");
    let [segment] = &ws.topology.automations[..] else {
        panic!("{:?}", ws.topology.automations)
    };
    assert_eq!(segment.target_node, rack.node_id);
    let drive = ParamIdx(fx_drive::DRIVE as u16);
    assert_eq!(segment.param, spec.inner_param(1, 1, drive).unwrap());
    assert_eq!(spec.locate_inner_param(segment.param), Some((1, 1, drive)));
    assert_eq!(
        (segment.from_value, segment.to_value),
        (2.0, 8.0),
        "values are read in the inner device's unit"
    );

    // Unnamed devices answer to their short name; the rack's name may be given.
    let ws = compile_source_str(
        "split.mz",
        &piece("automate bass.rack.lp.cutoff_hz in main: 200Hz -> 800Hz linear"),
    )
    .unwrap_or_else(|errs| panic!("{errs:?}"));
    let segment = &ws.topology.automations[0];
    let cutoff = ParamIdx(fx_lp::CUTOFF_HZ as u16);
    assert_eq!(
        segment.param,
        rack_spec(&ws).inner_param(0, 0, cutoff).unwrap()
    );
}

fn rack_spec(ws: &muz_score::CompiledWorkspace) -> RackSpec {
    ws.topology
        .devices
        .iter()
        .find_map(|d| d.extra.as_ref()?.rack.clone())
        .unwrap()
}

#[test]
fn X_kernels_rack_device_targets_are_checked() {
    // An unknown parameter of a rack device lists that device's parameters.
    let errs = compile_source_str(
        "split.mz",
        &piece("automate bass.grit.drve in main: 2.0 -> 8.0 linear"),
    )
    .unwrap_err();
    assert!(
        errs.iter().any(|d| d.code == "E0306"
            && d.message.contains("drve")
            && d.message.contains("tone_hz")),
        "{errs:?}"
    );
    // An unknown name lists the rack devices.
    let errs = compile_source_str(
        "split.mz",
        &piece("automate bass.gritty.drive in main: 2.0 -> 8.0 linear"),
    )
    .unwrap_err();
    assert!(
        errs.iter()
            .any(|d| d.code == "E0305" && d.message.contains("bass.grit")),
        "{errs:?}"
    );
    // Two rack devices with one name are ambiguous, never the first of them.
    let src = piece("automate bass.gain.gain_db in main: 0dB -> -6dB linear").replace(
        r#"[fx("fx.lp", { cutoff_hz: 200Hz })]"#,
        r#"[fx("fx.gain", { gain_db: -3dB })]"#,
    );
    let errs = compile_source_str("split.mz", &src).unwrap_err();
    assert!(
        errs.iter()
            .any(|d| d.code == "E0305" && d.message.contains("ambiguous")),
        "{errs:?}"
    );
}
