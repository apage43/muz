//! Export fidelity for modifiers, gestures and shapes beyond the first tests:
//! the remaining `with` modifiers, tempo changes, stdlib pattern transforms,
//! and losses that only a particular target can expose.

use super::*;

/// A one-part piece over two sections with different tempos.
fn one_part_piece(part_body: &str) -> String {
    format!(
        r#"piece matrix
meter 4/4
tempo 120bpm, b#1: 90bpm
key C major
form a:2 b:2

part keys in a : Poly {{
{part_body}
}}

part keys in b : Poly {{
{part_body}
}}

track keys_trk = keys -> synth.studio () -> master @ -3dB
"#
    )
}

fn dawproject_notes(
    ws: &CompiledWorkspace,
    out: &std::path::Path,
    track: &str,
) -> Vec<(f64, f64, u8, f32)> {
    let elements = project(out);
    let spine = &ws.topology.spine;
    let mut exported: Vec<_> = track_lane_elements(&elements, track)
        .into_iter()
        .filter(|(n, _)| n == "Note")
        .map(|(_, a)| {
            let time: f64 = a["time"].parse().unwrap();
            let duration: f64 = a["duration"].parse().unwrap();
            (
                beats_to_seconds(spine, time),
                beats_to_seconds(spine, time + duration),
                a["key"].parse().unwrap(),
                a["vel"].parse().unwrap(),
            )
        })
        .collect();
    sort_notes(&mut exported);
    exported
}

fn smf_notes(
    ws: &CompiledWorkspace,
    out: &std::path::Path,
    track: &str,
) -> Vec<(f64, f64, u8, f32)> {
    let import = read_smf_file(out).unwrap();
    let spine = &ws.topology.spine;
    let smf_track = import
        .tracks
        .iter()
        .find(|t| t.name.as_deref() == Some(track))
        .unwrap();
    let mut exported: Vec<_> = smf_track
        .notes
        .iter()
        .map(|n| {
            (
                seconds_at_tick(spine, n.start).0,
                seconds_at_tick(spine, n.end).0,
                n.key,
                n.velocity,
            )
        })
        .collect();
    sort_notes(&mut exported);
    exported
}

#[test]
fn modifier_matrix_exports_the_performed_notes() {
    let line =
        "| [c4 e4 g4]:e [c4 e4 g4]:e [d4 f4 a4]:e [d4 f4 a4]:e e4:q@vel(0.37) g4:q@staccato |";
    for modifier in [
        "roll(count = 4)",
        "displace(offset = 20ms)",
        "rubato(amount = 30ms, period = 4beats)",
        "groove(timing = [0.0, 0.02], vel = [1.0, 0.5], grid = 0.5beats)",
        "accent_bar_start(boost = 0.15)",
        "gate(70%)",
        "humanize(time = 15ms, vel = 20%)",
        "swing(62%), dynamics(start = 0.3, end = 0.9)",
    ] {
        let body = format!("  score {{\n    {line} * 2\n  }}\n  with {modifier}\n");
        let ws = compile(&one_part_piece(&body));
        let performed = performed_notes(&ws, "keys");
        let dir = tempfile::tempdir().unwrap();
        let daw = dir.path().join("m.dawproject");
        export_dawproject_performed(
            &ws.topology,
            &ws.parts,
            &ws.part_performance,
            &DawProjectOptions::default(),
            &daw,
        )
        .unwrap();
        assert_notes_match(
            &format!("dawproject {modifier}"),
            &dawproject_notes(&ws, &daw, "keys_trk"),
            &performed,
            2e-6,
            0.0,
        );
        let mid = dir.path().join("m.mid");
        let report =
            export_smf_performed(&ws.topology, &ws.parts, &ws.part_performance, &mid, false)
                .unwrap();
        assert_notes_match(
            &format!("smf {modifier}"),
            &smf_notes(&ws, &mid, "keys_trk"),
            &performed,
            1.0 / 48_000.0 + 1e-9,
            1e-4,
        );
        assert!(
            report
                .issues
                .iter()
                .all(|i| i.code != "timing.quantized" && i.code != "note.velocity_quantized"),
            "{modifier}: {report:?}"
        );
        // Section b runs at another tempo; the comparison must reach it.
        assert!(performed.iter().any(|n| n.0 > 4.5), "{modifier}");
    }
}

/// `@cc` and `@bend` export as clip lanes; `.express` becomes a per-note
/// timeline in DAWProject and a reported loss in SMF.
#[test]
fn per_note_gestures_and_expression_reach_both_formats() {
    let ws = compile(
        r#"piece gestures
meter 4/4
tempo 120bpm
key C major
form a:1

part keys in a : Poly {
  score { | c4:q@cc(11, 0.25) e4:q@bend(1.5) g4:q c5:q | }
}

part lead in a : Poly = score { | c5:h e5:h | }.express({ brightness: [[0, 0.2], [1, 0.9]] })

track keys_trk = keys -> synth.studio () -> master @ 0dB
track lead_trk = lead -> synth.studio () -> master @ 0dB
"#,
    );
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("g.dawproject");
    export_dawproject_performed(
        &ws.topology,
        &ws.parts,
        &ws.part_performance,
        &DawProjectOptions::default(),
        &out,
    )
    .unwrap();
    let elements = project(&out);
    let target = |lane: &[&(String, BTreeMap<String, String>)], expression: &str| {
        lane.iter().any(|(n, a)| {
            n == "Target" && a.get("expression").map(String::as_str) == Some(expression)
        })
    };
    let keys = track_lane_elements(&elements, "keys_trk");
    assert!(target(&keys, "channelController"));
    assert!(target(&keys, "pitchBend"));
    let lead = track_lane_elements(&elements, "lead_trk");
    assert!(target(&lead, "timbre"));

    let mid = dir.path().join("g.mid");
    let report =
        export_smf_performed(&ws.topology, &ws.parts, &ws.part_performance, &mid, false).unwrap();
    assert!(
        report
            .issues
            .iter()
            .any(|i| i.code == "note.expression" && i.node_path == "lead"),
        "{report:?}"
    );
    let import = read_smf_file(&mid).unwrap();
    let keys = import
        .tracks
        .iter()
        .find(|t| t.name.as_deref() == Some("keys_trk"))
        .unwrap();
    assert!(
        keys.controls.iter().any(|c| c.cc == 11),
        "{:?}",
        keys.controls
    );
    assert!(
        keys.pitch_bends
            .iter()
            .any(|b| (b.semitones - 1.5).abs() < 1e-3),
        "{:?}",
        keys.pitch_bends
    );
}

fn dawproject_report(
    ws: &CompiledWorkspace,
    strict: bool,
) -> Result<FidelityReport, InterchangeError> {
    let dir = tempfile::tempdir().unwrap();
    export_dawproject_performed(
        &ws.topology,
        &ws.parts,
        &ws.part_performance,
        &DawProjectOptions {
            strict,
            audio_stems: None,
        },
        &dir.path().join("x.dawproject"),
    )
}

/// Controllers and bends reach an external plugin through the host, but a
/// native device inside Muz2.clap ignores them: that must not pass strict.
#[test]
fn controllers_on_muz2_hosted_devices_are_reported() {
    let ws = compile(
        r#"piece cc_hosts
meter 4/4
tempo 120bpm
key C major
form a:1

part ext in a : Poly {
  score { | c4:q@cc(64, 1.0) e4:q@bend(1) g4:q c5:q | }
}
part native in a : Poly {
  score { | c4:q@cc(64, 1.0) e4:q g4:q c5:q | }
}
part bent in a : Poly {
  score { | c4:q e4:q@bend(-2) g4:q c5:q | }
}

track ext_trk = ext -> clap("/opt/plugins/Example.clap", {}) -> master @ 0dB
track native_trk = native -> synth.studio () -> master @ 0dB
track bent_trk = bent -> synth.studio () -> master @ 0dB
"#,
    );
    let report = dawproject_report(&ws, false).unwrap();
    let unsupported: Vec<_> = report
        .non_exact()
        .iter()
        .filter(|i| i.code == "gesture.muz2_unsupported")
        .map(|i| (i.node_path.as_str(), i.severity))
        .collect();
    assert_eq!(
        unsupported,
        [
            ("native", FidelitySeverity::Dropped),
            ("bent", FidelitySeverity::Dropped)
        ]
    );
    assert!(matches!(
        dawproject_report(&ws, true),
        Err(InterchangeError::StrictFidelityRejected(_))
    ));
}

/// A non-finite bend never becomes a plausible centred bend.
#[test]
fn non_finite_bends_are_dropped_and_reported() {
    let mut ws = compile(
        r#"piece nan_bend
meter 4/4
tempo 120bpm
key C major
form a:1

part keys in a : Poly {
  score { | c4:q e4:q g4:q c5:q | }
}

track keys_trk = keys -> clap("/opt/plugins/Example.clap", {}) -> master @ 0dB
"#,
    );
    ws.part_performance
        .entry("keys".into())
        .or_default()
        .gestures
        .push(muz_score::ScoreGesture::PitchBend {
            at: ScoreTick(CANONICAL_PPQ),
            semitones: f32::NAN,
        });
    let has_invalid = |report: &FidelityReport| {
        report.issues.iter().any(|i| {
            i.code == "gesture.pitch_bend_invalid" && i.severity == FidelitySeverity::Dropped
        })
    };
    let report = dawproject_report(&ws, false).unwrap();
    assert!(has_invalid(&report), "{report:?}");

    let dir = tempfile::tempdir().unwrap();
    let mid = dir.path().join("nan.mid");
    let report =
        export_smf_performed(&ws.topology, &ws.parts, &ws.part_performance, &mid, false).unwrap();
    assert!(has_invalid(&report), "{report:?}");
    assert!(
        read_smf_file(&mid).unwrap().tracks[1]
            .pitch_bends
            .is_empty()
    );
}

/// Bus pan travels once, inside the bus fader plugin.
#[test]
fn bus_pan_is_applied_once() {
    let ws = compile(
        r#"piece bus_pan
meter 4/4
tempo 120bpm
key C major
form a:1

part keys in a : Poly {
  score { | c4:q e4:q g4:q c5:q | }
}

track keys_trk = keys -> synth.studio () -> band @ 0dB
bus band = [fx.reverb()] -> master @ -2dB, pan = 0.5
"#,
    );
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("bus.dawproject");
    let report = export_dawproject_performed(
        &ws.topology,
        &ws.parts,
        &ws.part_performance,
        &DawProjectOptions {
            strict: true,
            audio_stems: None,
        },
        &out,
    )
    .unwrap();
    assert!(report.non_exact().is_empty(), "{report:?}");
    let elements = project(&out);
    let band = elements
        .iter()
        .position(|(n, a)| n == "Track" && a.get("name").map(String::as_str) == Some("band"))
        .unwrap();
    let channel_end = elements[band..]
        .iter()
        .position(|(n, _)| n == "Volume")
        .unwrap()
        + band;
    let channel = &elements[band..=channel_end];
    let pan = channel.iter().find(|(n, _)| n == "Pan").unwrap();
    assert_eq!(pan.1["value"], "0.5", "channel pan stays centred");
    assert!(channel.iter().any(|(n, a)| n == "RealParameter"
        && a["name"] == "pan"
        && a["value"].parse::<f32>().unwrap() == 0.5));
}

/// The `level` lane reaches a plugin as CLAP volume, so it exports as the
/// per-note gain timeline; lanes DAWProject cannot name are reported.
#[test]
fn level_lane_exports_as_gain_for_plugins() {
    let ws = compile(
        r#"piece level_lane
meter 4/4
tempo 120bpm
key C major
form a:1

part keys in a : Poly = score { | c4:h e4:h | }.express({ level: [[0, 0.3], [1, 0.8]] })
part lead in a : Poly = score { | c5:h e5:h | }.express({ vibrato: 0.4 })

track keys_trk = keys -> clap("/opt/plugins/Example.clap", {}) -> master @ 0dB
track lead_trk = lead -> clap("/opt/plugins/Example.clap", {}) -> master @ 0dB
"#,
    );
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("level.dawproject");
    let report = export_dawproject_performed(
        &ws.topology,
        &ws.parts,
        &ws.part_performance,
        &DawProjectOptions::default(),
        &out,
    )
    .unwrap();
    let expression_issues: Vec<_> = report
        .non_exact()
        .iter()
        .filter(|i| i.code.starts_with("note.expression"))
        .map(|i| (i.code.as_str(), i.node_path.as_str()))
        .collect();
    assert_eq!(expression_issues, [("note.expression_unmapped", "lead")]);
    let elements = project(&out);
    let keys = track_lane_elements(&elements, "keys_trk");
    let gain = keys
        .iter()
        .position(|(n, a)| n == "Target" && a.get("expression").map(String::as_str) == Some("gain"))
        .expect("gain timeline");
    let values: Vec<&str> = keys[gain + 1..]
        .iter()
        .take_while(|(n, _)| n == "RealPoint")
        .map(|(_, a)| a["value"].as_str())
        .collect();
    assert_eq!(values, ["0.30000001192092896", "0.800000011920929"]);
}
