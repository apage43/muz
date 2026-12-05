//! The interchange layer reads the shared device catalogue.

use crate::{DawProjectOptions, NATIVE_DEVICE_TYPE_IDS, export_dawproject};
use muz_score::compile_source_str;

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

/// A blank asset or zone path must reach `instantiate_kernel` blank (where it
/// is a `MissingAsset` / `ZoneWithoutPath` error). Joined to the piece root it
/// used to become the piece directory, which `sampler.sfz` would load as a
/// sample directory.
#[test]
fn blank_asset_and_zone_paths_stay_blank_when_resolved_against_the_piece() {
    use muz_types::*;
    let root = tempfile::tempdir().unwrap();
    let blank_zone = SampleZoneSpec {
        path: String::new(),
        ..SampleZoneSpec::default()
    };
    let dev = DeviceInstanceSpec {
        node_id: NodeId(1),
        path: "t.instrument".into(),
        spec: builtin_device_spec("sampler.zones").unwrap(),
        param_values: vec![],
        voice_mode: VoiceMode::Poly,
        patch: None,
        asset_path: Some(String::new()),
        plugin_bundle_id: None,
        extra: Some(Box::new(DeviceExtraSpec {
            zones: vec![blank_zone.clone()],
            kit: Some(KitSpec {
                voices: vec![KitVoiceSpec {
                    name: "kick".into(),
                    midi_note: 36,
                    source: KitVoiceSource::Sample(Box::new(blank_zone)),
                    gain_db: 0.,
                    pan_bias: 0.,
                    choke_group: None,
                }],
            }),
            ..Default::default()
        })),
    };
    let resolved = muz_score::resolve_device_paths(&dev, root.path());
    assert_eq!(resolved.asset_path.as_deref(), Some(""));
    let extra = resolved.extra.unwrap();
    assert_eq!(extra.zones[0].path, "");
    match &extra.kit.unwrap().voices[0].source {
        KitVoiceSource::Sample(zone) => assert_eq!(zone.path, ""),
        other => panic!("{other:?}"),
    }
    // Non-blank relative paths that exist under the root still resolve.
    std::fs::write(root.path().join("a.wav"), b"").unwrap();
    assert_eq!(
        muz_score::resolve_relative_asset(root.path(), "a.wav"),
        root.path().join("a.wav").to_string_lossy()
    );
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
    let report = export_dawproject(
        &ws.topology,
        &ws.parts,
        &ws.part_performance,
        &DawProjectOptions::default(),
        &out,
    )
    .expect("export succeeds");
    // Every device is hosted; the only loss is the bowed string's per-note
    // variation, which follows tone ids a host cannot carry.
    assert!(
        report
            .issues
            .iter()
            .all(|i| i.code == "device.muz2_state" || i.code == "note.tone_identity"),
        "{report:?}"
    );
    let losses: Vec<_> = report.non_exact().iter().map(|i| i.code.as_str()).collect();
    assert_eq!(losses, ["note.tone_identity"]);
}
