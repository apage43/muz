//! The interchange layer reads the shared device catalogue.

use crate::{NATIVE_DEVICE_TYPE_IDS, export_dawproject};
use muz_score::compile_source_str;
use std::collections::BTreeMap;

#[test]
fn native_ids_are_the_catalogue() {
    assert!(
        NATIVE_DEVICE_TYPE_IDS
            .iter()
            .copied()
            .eq(muz_types::builtin_device_type_ids())
    );
}

#[test]
fn sampler_sfz_accepts_release_and_attack_overrides() {
    use muz_types::devices::param::sampler_sfz::{ATTACK_MS, RELEASE_S};
    let src = r#"piece sfz_overrides
meter 4/4
tempo 100bpm
form a:1

part p in a : Poly {
  score {
    | c4:w |
  }
}

track t = p -> sampler.sfz("strings/legato.sfz", { release: 400ms, attack: 5ms }) -> master
track u = p -> sampler.sfz("strings/legato.sfz", release_s = 0.25s) -> master
"#;
    let ws = compile_source_str("sfz_overrides.mz", src).expect("fixture compiles");
    let value = |path: &str, slot: usize| {
        let d = ws
            .topology
            .devices
            .iter()
            .find(|d| d.path == path)
            .unwrap_or_else(|| panic!("no device {path}"));
        d.param_values
            .iter()
            .rev()
            .find(|(idx, _)| usize::from(idx.0) == slot)
            .map(|&(_, v)| v)
    };
    assert_eq!(value("t.instrument", RELEASE_S), Some(0.4));
    assert_eq!(value("t.instrument", ATTACK_MS), Some(5.));
    assert_eq!(value("u.instrument", RELEASE_S), Some(0.25));
    // Unset overrides carry the catalogue's "keep the program" default.
    assert_eq!(value("u.instrument", ATTACK_MS), Some(-1.));
}

#[test]
fn every_catalogue_device_exports_exactly_under_strict() {
    // Devices added to the catalogue after the interchange layer was written
    // used to export as `device.unhosted_kernel`, so `--strict` rejected them.
    let src = r#"piece catalogue_export
meter 4/4
tempo 100bpm
form a:1

part p in a : Poly {
  score {
    | c4:w |
  }
}

track t = p -> synth.bowed_string() -> [fx.stage(), fx.reverb()] -> master
"#;
    let ws = compile_source_str("catalogue_export.mz", src).expect("fixture compiles");
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("catalogue.dawproject");
    let report = export_dawproject(&ws.topology, &ws.parts, &BTreeMap::new(), &out, true)
        .expect("strict export succeeds");
    assert!(report.passes_strict(), "{report:?}");
    assert!(
        report.issues.iter().all(|i| i.code == "device.muz2_state"),
        "{report:?}"
    );
}
