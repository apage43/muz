//! The export treats a device as an external plugin exactly when the
//! renderer hosts it as one.

use super::*;

const PIECE: &str = r#"piece external
meter 4/4
tempo 120bpm
key C major
form a:1

part keys in a : Poly {
  score {
    | c4:q e4:q g4:h |
  }
}

track keys_trk = keys -> synth.studio () -> [fx.gain()] -> master
"#;

/// A type id that only looks like a plugin format (no plugin category, no
/// bundle id) is not hosted as an external plugin by the renderer, so the
/// export does not reference it as one either: it is an unknown native
/// device, reported as such.
#[test]
fn a_vst3_looking_type_id_is_not_an_external_plugin() {
    let mut ws = compile(PIECE);
    let device = std::sync::Arc::make_mut(&mut ws.topology)
        .devices
        .iter_mut()
        .find(|d| d.path == "keys_trk.gain")
        .unwrap();
    device.spec.type_id = "vst3:0123456789abcdef".into();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("external.dawproject");
    let report = export_dawproject(
        &muz_perform::PerformancePlan::new(&ws, &ws.topology),
        &DawProjectOptions::default(),
        &out,
    )
    .unwrap();
    let codes: Vec<_> = report
        .issues
        .iter()
        .filter(|i| i.node_path == "keys_trk.gain")
        .map(|i| i.code.as_str())
        .collect();
    assert_eq!(codes, ["device.unhosted_kernel"]);
    let project = String::from_utf8(read_entry(&out, "project.xml")).unwrap();
    assert!(!project.contains("Vst3Plugin"), "{project}");
}
