//! Host automation of a `Muz2.clap` parameter that the plugin glides (the
//! live smoothing policy) is reported; automation it applies exactly is not.

use super::*;

const PIECE: &str = r#"piece automated
meter 4/4
tempo 120bpm
key C major
form a:2

part keys in a : Poly {
  score {
    | c4:q e4:q g4:q c5:q | * 2
  }
}

track keys_trk = keys -> synth.studio () -> [fx.gain()] -> master @ -3dB
"#;

/// Exports `PIECE` with `param` of `path` automated to `value` for the beat
/// at `at`.
fn smoothed_paths(path: &str, param: u16, at: i64, value: f32) -> Vec<String> {
    let mut ws = compile(PIECE);
    let node = ws
        .topology
        .devices
        .iter()
        .find(|d| d.path == path)
        .unwrap()
        .node_id;
    let beat = CANONICAL_PPQ;
    std::sync::Arc::make_mut(&mut ws.topology)
        .automations
        .push(AutomationSegment {
            target_node: node,
            node_path: path.into(),
            param: ParamIdx(param),
            span: TickSpan {
                start: ScoreTick(at * beat),
                end: ScoreTick((at + 1) * beat),
            },
            from_value: value,
            to_value: value,
            smooth: false,
            waypoints: Vec::new(),
        });
    let dir = tempfile::tempdir().unwrap();
    let report = export_dawproject(
        &muz_perform::PerformancePlan::new(&ws, &ws.topology),
        &DawProjectOptions::default(),
        &dir.path().join("automated.dawproject"),
    )
    .unwrap();
    report
        .non_exact()
        .iter()
        .filter(|i| i.code == "automation.host_smoothed")
        .map(|i| i.node_path.clone())
        .collect()
}

#[test]
fn automation_the_plugin_glides_is_approximated() {
    // `gain_db` is continuous: the host's change glides over the live ramp.
    assert_eq!(
        smoothed_paths("keys_trk.gain", 0, 1, 1.0),
        ["keys_trk.gain"]
    );
    // `invert` is a toggle, which switches at once.
    assert!(smoothed_paths("keys_trk.gain", 1, 1, 1.0).is_empty());
    // A lane that starts away from the state's value glides there too: the
    // host sends it to a plugin already running, not at its first frame.
    assert_eq!(
        smoothed_paths("keys_trk.gain", 0, 0, 1.0),
        ["keys_trk.gain"]
    );
    // A lane that holds the state's value throughout changes nothing.
    assert!(smoothed_paths("keys_trk.gain", 0, 0, 0.0).is_empty());
}
