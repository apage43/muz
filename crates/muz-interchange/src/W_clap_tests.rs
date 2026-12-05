//! What a `DAWProject` export reports for native devices hosted in
//! `Muz2.clap`, which reads controllers, pitch wheel and every CLAP note
//! expression: only what the host's MIDI resolution or `Muz2.clap`'s lane
//! mapping cannot carry is reported.

use crate::{
    tests::{parse_xml, read_entry},
    *,
};
use muz_score::{CompiledWorkspace, compile_source_str};
use std::collections::BTreeMap;

fn compile(source: &str) -> CompiledWorkspace {
    compile_source_str("probe.mz", source).expect("fixture compiles")
}

/// `(element name, attributes)` in document order.
type Elements = Vec<(String, BTreeMap<String, String>)>;

fn export(ws: &CompiledWorkspace) -> (FidelityReport, Elements) {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("x.dawproject");
    let report = export_dawproject_performed(
        &ws.topology,
        &ws.parts,
        &ws.part_performance,
        &DawProjectOptions::default(),
        &out,
    )
    .unwrap();
    let xml = String::from_utf8(read_entry(&out, "project.xml")).unwrap();
    (report, parse_xml(&xml))
}

fn losses(report: &FidelityReport) -> Vec<(&str, &str)> {
    report
        .non_exact()
        .iter()
        .map(|i| (i.code.as_str(), i.node_path.as_str()))
        .filter(|(code, _)| *code != "device.external_reference_path")
        .collect()
}

/// `(expression, values)` of each per-note timeline in the clip of `track`.
fn note_timelines(
    elements: &[(String, BTreeMap<String, String>)],
    track: &str,
) -> Vec<(String, Vec<String>)> {
    let id = &elements
        .iter()
        .find(|(n, a)| n == "Track" && a.get("name").map(String::as_str) == Some(track))
        .unwrap()
        .1["id"];
    let mut inside = false;
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    for (name, attrs) in elements {
        if name == "Lanes" && attrs.contains_key("track") {
            inside = attrs["track"] == *id;
            continue;
        }
        if matches!(name.as_str(), "Markers" | "TempoAutomation") {
            inside = false;
        }
        if !inside {
            continue;
        }
        match name.as_str() {
            "Target" => match attrs.get("expression") {
                Some(e) if attrs.get("channel").is_none() => out.push((e.clone(), Vec::new())),
                _ => {}
            },
            "RealPoint" => {
                if let Some(last) = out.last_mut() {
                    last.1.push(attrs["value"].clone());
                }
            }
            _ => {}
        }
    }
    out
}

#[test]
fn controllers_beyond_midi_resolution_are_reported_for_muz2_devices() {
    let ws = compile(
        r#"piece controllers
meter 4/4
tempo 120bpm
key C major
form a:1

part half in a : Poly { score { | c4:q@cc(1, 0.5) e4:q g4:q c5:q | } }
part entry in a : Poly { score { | c4:q@cc(6, 1.0) e4:q g4:q c5:q | } }
part wide in a : Poly { score { | c4:q@bend(3) e4:q g4:q c5:q | } }
part steps in a : Poly { score { | c4:q@cc(1, 1.0) e4:q@bend(-2) g4:q@cc(64, 0.0) c5:q@bend(0.5) | } }
part ext in a : Poly { score { | c4:q@cc(1, 0.5) e4:q@cc(6, 1.0) g4:q@bend(3) c5:q | } }

track half_trk = half -> synth.studio () -> master @ 0dB
track entry_trk = entry -> synth.studio () -> master @ 0dB
track wide_trk = wide -> synth.studio () -> master @ 0dB
track steps_trk = steps -> synth.studio () -> master @ 0dB
track ext_trk = ext -> clap("/opt/plugins/Example.clap", {}) -> master @ 0dB
"#,
    );
    let (report, _) = export(&ws);
    assert_eq!(
        losses(&report),
        [
            ("gesture.cc_quantized", "half"),
            ("gesture.cc_reserved", "entry"),
            ("gesture.pitch_bend_out_of_range", "wide"),
        ]
    );
}

#[test]
fn note_expressions_reach_muz2_devices_on_their_own_lanes() {
    let ws = compile(
        r#"piece expressions
meter 4/4
tempo 120bpm
key C major
form a:1

part vol in a : Poly = score { | c4:h e4:h | }.express({ volume: 0.5 })
part lvl in a : Poly = score { | c4:h e4:h | }.express({ level: 0.5 })
part pan in a : Poly = score { | c4:h e4:h | }.express({ pan: -0.5 })
part tun in a : Poly = score { | c4:h e4:h | }.express({ tuning: 0.5 })
part bow in a : Poly = score { | c4:h e4:h | }.express({ tuning: 0.5 })
part ext in a : Poly = score { | c4:h e4:h | }.express({ pan: -0.5, tuning: 0.5 })

track vol_trk = vol -> synth.studio () -> master @ 0dB
track lvl_trk = lvl -> synth.studio () -> master @ 0dB
track pan_trk = pan -> synth.studio () -> master @ 0dB
track tun_trk = tun -> synth.studio () -> master @ 0dB
track bow_trk = bow -> synth.bowed_string () -> master @ 0dB
track ext_trk = ext -> clap("/opt/plugins/Example.clap", {}) -> master @ 0dB
"#,
    );
    let (report, elements) = export(&ws);
    // `level` arrives on the `volume` lane.
    assert_eq!(
        losses(&report),
        [
            ("note.expression_mapped", "lvl"),
            // The bowed string varies notes by tone identity.
            ("note.tone_identity", "bow"),
        ]
    );
    let timelines = |track| note_timelines(&elements, track);
    let one = |e: &str, v: &str| (e.to_owned(), vec![v.to_owned()]);
    assert_eq!(
        timelines("vol_trk"),
        [one("gain", "0.5"), one("gain", "0.5")]
    );
    // Pan travels centred on 0.5.
    assert_eq!(
        timelines("pan_trk"),
        [one("pan", "0.25"), one("pan", "0.25")]
    );
    // A synth without a tuning lane ignores it, in the renderer and here.
    assert!(timelines("tun_trk").is_empty());
    let tuning = one("transpose", "0.5");
    assert_eq!(timelines("bow_trk"), [tuning.clone(), tuning.clone()]);
    let ext = timelines("ext_trk");
    assert!(
        ext.contains(&one("pan", "0.25")) && ext.contains(&tuning),
        "{ext:?}"
    );
}

#[test]
fn glides_on_muz2_devices_are_exact_only_when_instant() {
    let mut ws = compile(
        r#"piece glides
meter 4/4
tempo 120bpm
key C major
form a:1

part held in a : Poly { score { | c4~>e4:h g4:h | } }
part timed in a : Poly { score { | c4~>e4:h@glide(40ms) g4:h | } }
part bowed in a : Poly { score { | c4~>e4:h g4:h | } }

track held_trk = held -> synth.studio () -> master @ 0dB
track timed_trk = timed -> synth.studio () -> master @ 0dB
track bowed_trk = bowed -> synth.bowed_string () -> master @ 0dB
"#,
    );
    // `~>` glides for 35 ms unless told otherwise; make two of them instant.
    for part in ["held", "bowed"] {
        for event in &mut ws.parts.get_mut(part).unwrap().events {
            let muz_score::ScoreEvent::Voicing { tones, .. } = event;
            for tie in tones.iter_mut().filter_map(|t| t.tie_from.as_mut()) {
                tie.glide = muz_types::Seconds(0.0);
            }
        }
    }
    let (report, elements) = export(&ws);
    // The instant change is one held step of the tuning timeline.
    assert_eq!(
        note_timelines(&elements, "held_trk"),
        [("transpose".to_owned(), vec!["0".to_owned(), "4".to_owned()])]
    );
    assert_eq!(
        losses(&report),
        [
            ("note.glide_mapped", "timed"),
            ("note.tone_identity", "bowed"),
            ("note.glide_mapped", "bowed"),
        ]
    );
}

#[test]
fn the_tuning_lane_follows_the_device_muz2_hosts() {
    assert!(!muz2_tuning_is_lane("synth.studio", None));
    assert!(muz2_tuning_is_lane("sampler.sfz", None));
    assert!(muz2_tuning_is_lane("synth.bowed_string", None));
    assert!(!muz2_tuning_is_lane("fx.gain", None));
    assert!(!muz2_tuning_is_lane("plugin.some_synth", None));
}
