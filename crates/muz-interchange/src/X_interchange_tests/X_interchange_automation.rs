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

/// Exports `PIECE` with one automation step at `at` on `param` of `path`.
fn smoothed_paths(path: &str, param: u16, at: i64) -> Vec<String> {
    let mut ws = compile(PIECE);
    let node = ws
        .topology
        .devices
        .iter()
        .find(|d| d.path == path)
        .unwrap()
        .node_id;
    let beat = CANONICAL_PPQ;
    ws.topology.automations.push(AutomationSegment {
        target_node: node,
        node_path: path.into(),
        param: ParamIdx(param),
        span: TickSpan {
            start: ScoreTick(at * beat),
            end: ScoreTick((at + 1) * beat),
        },
        from_value: 1.0,
        to_value: 1.0,
        smooth: false,
        waypoints: Vec::new(),
    });
    let dir = tempfile::tempdir().unwrap();
    let report = export_dawproject(
        &ws.topology,
        &ws.parts,
        &ws.part_performance,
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
    assert_eq!(smoothed_paths("keys_trk.gain", 0, 1), ["keys_trk.gain"]);
    // `invert` is a toggle, which switches at once.
    assert!(smoothed_paths("keys_trk.gain", 1, 1).is_empty());
    // A value at the very start is the plugin's starting state.
    assert!(smoothed_paths("keys_trk.gain", 0, 0).is_empty());
}
