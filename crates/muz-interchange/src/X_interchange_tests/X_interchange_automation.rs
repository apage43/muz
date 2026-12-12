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
fn export_move(path: &str, param: u16, at: i64, value: f32) -> (FidelityReport, Elements) {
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
    let out = dir.path().join("automated.dawproject");
    let report = export_dawproject(
        &muz_perform::PerformancePlan::new(&ws, &ws.topology),
        &DawProjectOptions::default(),
        &out,
    )
    .unwrap();
    (report, project(&out))
}

fn smoothed_paths(path: &str, param: u16, at: i64, value: f32) -> Vec<String> {
    export_move(path, param, at, value)
        .0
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

fn cutoff(elements: &Elements) -> &BTreeMap<String, String> {
    let instrument = elements
        .iter()
        .position(|(n, a)| n == "ClapPlugin" && a["name"] == "keys_trk.instrument")
        .unwrap();
    &elements[instrument + 1..]
        .iter()
        .take_while(|(n, _)| n != "ClapPlugin")
        .find(|(n, a)| n == "RealParameter" && a["parameterID"] == "1")
        .unwrap()
        .1
}

pub(super) fn cutoff_points(elements: &Elements) -> Vec<(&str, &str, &str)> {
    let id = &cutoff(elements)["id"];
    let target = elements
        .iter()
        .position(|(n, a)| n == "Target" && a.get("parameter") == Some(id))
        .unwrap();
    let points = &elements[target - 1];
    assert_eq!(points.0, "Points");
    assert_eq!(points.1["unit"], "normalized");
    elements[target + 1..]
        .iter()
        .take_while(|(n, _)| n == "RealPoint")
        .map(|(_, a)| {
            (
                a["time"].as_str(),
                a["value"].as_str(),
                a["interpolation"].as_str(),
            )
        })
        .collect::<Vec<_>>()
}

#[test]
fn cutoff_outside_host_range_is_clipped_and_reported() {
    for (hz, fraction) in [(10., "0"), (21_000., "1")] {
        let (report, elements) = export_move("keys_trk.instrument", 1, 0, hz);
        assert!(
            report
                .non_exact()
                .iter()
                .any(|issue| issue.code == "automation.out_of_range")
        );
        let points = cutoff_points(&elements);
        assert!(!points.is_empty());
        assert!(points.iter().all(|p| p.1 == fraction));
    }
}

#[test]
fn automated_cutoff_uses_linear_clap_fractions_without_changing_the_preset() {
    let dir = tempfile::tempdir().unwrap();
    let source = PIECE.replace("synth.studio ()", "synth.studio(cutoff = 1800Hz)");
    let export = |automation: &str| {
        let ws = compile(&format!("{source}{automation}"));
        let out = dir.path().join("cutoff.dawproject");
        export_dawproject(
            &muz_perform::PerformancePlan::new(&ws, &ws.topology),
            &DawProjectOptions::default(),
            &out,
        )
        .unwrap();
        let elements = project(&out);
        let path = &elements
            .iter()
            .skip_while(|(n, a)| !(n == "ClapPlugin" && a["name"] == "keys_trk.instrument"))
            .find(|(n, _)| n == "State")
            .unwrap()
            .1["path"];
        let preset = read_entry(&out, path);
        (elements, preset)
    };
    let (plain, preset) = export("");
    assert_eq!(cutoff(&plain)["unit"], "hertz");
    assert_eq!(cutoff(&plain)["value"], "1800");
    let (automated, automated_preset) = export(
        r#"automate keys_trk.instrument.cutoff_hz = curve([[0beats, 1800Hz], [4beats, 400Hz]], "step")
"#,
    );
    assert_eq!(automated_preset, preset);
    let param = cutoff(&automated);
    assert_eq!(param["unit"], "normalized");
    assert_eq!(param["min"], "0");
    assert_eq!(param["max"], "1");
    assert_eq!(param["value"], "0.0890890890890891");
    assert_eq!(
        cutoff_points(&automated),
        [
            ("0", "0.0890890890890891", "hold"),
            ("4", "0.01901901901901902", "hold")
        ]
    );
}
