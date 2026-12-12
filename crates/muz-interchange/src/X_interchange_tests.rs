//! Export fidelity against the performed timeline (`lower_part_performed`, the
//! lowering `mz render` plays), the SMF reader, and graph representation.

use crate::{
    notes::seconds_at_tick,
    tests::{parse_xml, read_entry},
    *,
};
use muz_perform::lower_part_performed;
use muz_score::{CompiledWorkspace, compile_source_str};
use muz_types::*;
use std::collections::BTreeMap;

mod X_interchange_automation;
mod X_interchange_external;
mod X_interchange_import;
mod X_interchange_state;
mod X_interchange_verify;

type Elements = Vec<(String, BTreeMap<String, String>)>;

#[test]
fn smf_reports_controller_resolution_and_reserved_controllers() {
    let ws = compile(
        r#"piece cc_probe
meter 4/4
tempo 120bpm
key C major
form a:1

part keys in a : Poly {
  score {
    | c4:q@cc(1, 0.5) e4:q@cc(88, 1.0) g4:q@cc(7, 1.0) c5:q |
  }
}

track keys_trk = keys -> synth.studio () -> master @ -3dB
"#,
    );
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("cc.mid");
    let report = export_smf(
        &muz_perform::PerformancePlan::new(&ws, &ws.topology),
        &out,
        false,
    )
    .unwrap();
    let codes: Vec<_> = report.non_exact().iter().map(|i| i.code.as_str()).collect();
    assert_eq!(codes, ["gesture.cc_quantized", "gesture.cc_reserved"]);
    let import = read_smf_file(&out).unwrap();
    let controls: Vec<_> = import.tracks[1]
        .controls
        .iter()
        .map(|c| (c.cc, (c.value * 127.0).round() as u8))
        .collect();
    // CC 88 reads back as a velocity prefix, hence the reported conflict.
    assert_eq!(controls, [(1, 64), (7, 127)]);
}

fn compile(source: &str) -> CompiledWorkspace {
    compile_source_str("probe.mz", source).expect("fixture compiles")
}

/// Several modifiers that move, add and reshape notes, plus gestures.
const PERFORMED: &str = r#"piece performed_probe
meter 4/4
tempo 120bpm
key C major
form a:2

part keys in a : Poly {
  score {
    | [c4 e4 g4]:e [c4 e4 g4]:e [d4 f4 a4]:e [d4 f4 a4]:e e4:q g4:q | * 2
  }
  with swing(66%), humanize(time = 10ms, vel = 10%), strum(down 12ms)
}

part perc in a : Poly {
  score {
    | c3:q e3:q g3:q c4:q | * 2
  }
  with flam(offset = 25ms, vel = 55%), dynamics(start = 0.4, end = 1.0)
}

part pad in a : Poly {
  score {
    | [c3 g3]:h [d3 a3]:h | * 2
  }
  with releases(), pedal(), vibrato(rate = 5.5, depth = 30)
}

track keys_trk = keys -> synth.studio () -> master @ -3dB
track perc_trk = perc -> synth.studio () -> master @ -3dB
track pad_trk = pad -> synth.studio () -> master @ -3dB
"#;

/// `(onset s, release s, key, velocity)` of every performed tone, sorted.
fn performed_notes(ws: &CompiledWorkspace, part_id: &str) -> Vec<(f64, f64, u8, f32)> {
    let performed = lower_part_performed(
        &ws.parts[part_id].score,
        Some(&ws.parts[part_id].performance),
        &ws.topology.spine,
    )
    .unwrap();
    assert!(
        performed.tones.iter().all(|t| t.tie_from.is_none()),
        "fixture has no ties"
    );
    let mut notes: Vec<_> = performed
        .tones
        .iter()
        .map(|t| {
            (
                t.onset.0,
                t.release.0,
                t.pitch_midi.round() as u8,
                t.velocity,
            )
        })
        .collect();
    sort_notes(&mut notes);
    notes
}

fn sort_notes(notes: &mut [(f64, f64, u8, f32)]) {
    notes.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.2.cmp(&b.2)));
}

fn beats_to_seconds(spine: &FormSpine, beats: f64) -> f64 {
    let tick = (beats * CANONICAL_PPQ as f64).round() as i64;
    seconds_at_tick(spine, ScoreTick(tick)).0
}

fn project(path: &std::path::Path) -> Elements {
    parse_xml(&String::from_utf8(read_entry(path, "project.xml")).unwrap())
}

/// `(name, attributes)` of every element inside the arrangement lanes of the
/// structure track named `track`.
fn track_lane_elements<'a>(
    elements: &'a Elements,
    track: &str,
) -> Vec<&'a (String, BTreeMap<String, String>)> {
    let id = &elements
        .iter()
        .find(|(n, a)| n == "Track" && a.get("name").map(String::as_str) == Some(track))
        .unwrap()
        .1["id"];
    let mut inside = false;
    let mut out = Vec::new();
    for element in elements {
        if element.0 == "Lanes" && element.1.contains_key("track") {
            inside = element.1["track"] == *id;
            continue;
        }
        if matches!(element.0.as_str(), "Markers" | "TempoAutomation") {
            inside = false;
        }
        if inside {
            out.push(element);
        }
    }
    out
}

fn assert_notes_match(
    label: &str,
    exported: &[(f64, f64, u8, f32)],
    performed: &[(f64, f64, u8, f32)],
    time_tolerance: f64,
    velocity_tolerance: f32,
) {
    assert_eq!(exported.len(), performed.len(), "{label}: note count");
    for (e, p) in exported.iter().zip(performed) {
        assert!(
            (e.0 - p.0).abs() <= time_tolerance,
            "{label}: onset {e:?} vs performed {p:?}"
        );
        assert!(
            (e.1 - p.1).abs() <= time_tolerance,
            "{label}: release {e:?} vs performed {p:?}"
        );
        assert_eq!(e.2, p.2, "{label}: key {e:?} vs performed {p:?}");
        assert!(
            (e.3 - p.3).abs() <= velocity_tolerance,
            "{label}: velocity {e:?} vs performed {p:?}"
        );
    }
}

#[test]
fn dawproject_notes_follow_the_performed_timeline() {
    let ws = compile(PERFORMED);
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("performed.dawproject");
    let report = export_dawproject(
        &muz_perform::PerformancePlan::new(&ws, &ws.topology),
        &DawProjectOptions::default(),
        &out,
    )
    .unwrap();
    // Everything is exact, the pad's pedal and vibrato included: Muz2.clap
    // hands the native synth the same controller and bend gestures.
    assert!(report.passes_strict(), "{report:?}");

    let elements = project(&out);
    let spine = &ws.topology.spine;
    for (track, part) in [
        ("keys_trk", "keys"),
        ("perc_trk", "perc"),
        ("pad_trk", "pad"),
    ] {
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
        assert_notes_match(track, &exported, &performed_notes(&ws, part), 2e-6, 0.0);
    }

    // The flam doubles the attacks and the releases add one tone per note.
    let count = |track| {
        track_lane_elements(&elements, track)
            .into_iter()
            .filter(|(n, _)| n == "Note")
            .count()
    };
    assert_eq!(count("perc_trk"), 16);
    assert_eq!(count("pad_trk"), 16);
}

#[test]
fn dawproject_carries_pedal_and_vibrato_gestures() {
    let ws = compile(PERFORMED);
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("gestures.dawproject");
    export_dawproject(
        &muz_perform::PerformancePlan::new(&ws, &ws.topology),
        &DawProjectOptions::default(),
        &out,
    )
    .unwrap();
    let elements = project(&out);
    let pad = track_lane_elements(&elements, "pad_trk");
    let performed = lower_part_performed(
        &ws.parts["pad"].score,
        Some(&ws.parts["pad"].performance),
        &ws.topology.spine,
    )
    .unwrap();
    let pedal: Vec<f32> = performed
        .extra_gestures
        .iter()
        .filter_map(|(_, k)| match k {
            GestureKind::ControlChange { cc: 64, value } => Some(*value),
            _ => None,
        })
        .collect();
    let bends = performed
        .extra_gestures
        .iter()
        .filter(|(_, k)| matches!(k, GestureKind::PitchBend { .. }))
        .count();
    assert!(!pedal.is_empty() && bends > 0);

    // Points following each Target, per lane.
    let mut lanes: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    let mut current: Option<String> = None;
    for (name, attrs) in &pad {
        match name.as_str() {
            "Target" => {
                current = match attrs.get("expression").map(String::as_str) {
                    Some("channelController") => Some(format!("cc{}", attrs["controller"])),
                    Some("pitchBend") => Some("bend".into()),
                    _ => None,
                }
            }
            "RealPoint" => {
                if let Some(lane) = &current {
                    lanes
                        .entry(lane.clone())
                        .or_default()
                        .push(attrs["value"].parse().unwrap());
                }
            }
            "Note" | "Notes" => current = None,
            _ => {}
        }
    }
    let exported_pedal: Vec<f32> = lanes["cc64"].iter().map(|v| *v as f32).collect();
    assert_eq!(exported_pedal, pedal);
    assert_eq!(lanes["bend"].len(), bends);
}

#[test]
fn smf_notes_and_gestures_follow_the_performed_timeline() {
    let ws = compile(PERFORMED);
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("performed.mid");
    let report = export_smf(
        &muz_perform::PerformancePlan::new(&ws, &ws.topology),
        &out,
        false,
    )
    .unwrap();
    // Neither quantisation nor velocity resolution loses anything here.
    assert!(
        report.issues.iter().all(|i| !matches!(
            i.code.as_str(),
            "timing.quantized" | "note.velocity_quantized"
        )),
        "{report:?}"
    );

    let import = read_smf_file(&out).unwrap();
    assert_eq!(import.ticks_per_beat, SMF_TICKS_PER_BEAT);
    // The first flam grace note shares its main note's key and start, which
    // MIDI cannot tell apart; the exporter reports it and the reader pairs
    // the offs first-in, first-out.
    assert!(
        import
            .issues
            .iter()
            .all(|i| matches!(i, SmfReadIssue::OverlappingSameKey { key: 48, .. })),
        "{:?}",
        import.issues
    );
    assert!(
        report
            .issues
            .iter()
            .any(|i| i.code == "note.overlap_same_key")
    );
    let spine = &ws.topology.spine;
    let tolerance = 1.0 / 48_000.0 + 1e-9;
    for (track, part) in [
        ("keys_trk", "keys"),
        ("perc_trk", "perc"),
        ("pad_trk", "pad"),
    ] {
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
        assert_notes_match(
            track,
            &exported,
            &performed_notes(&ws, part),
            tolerance,
            1e-4,
        );
    }

    let pad = import
        .tracks
        .iter()
        .find(|t| t.name.as_deref() == Some("pad_trk"))
        .unwrap();
    let performed = lower_part_performed(
        &ws.parts["pad"].score,
        Some(&ws.parts["pad"].performance),
        spine,
    )
    .unwrap();
    // Chord tones bend in parallel: compare as time-ordered multisets.
    let frame = |seconds: f64| (seconds * 48_000.0).round() as i64;
    let mut bends: Vec<(i64, f32)> = performed
        .extra_gestures
        .iter()
        .filter_map(|(at, k)| match k {
            GestureKind::PitchBend { semitones } => Some((frame(at.0), *semitones)),
            _ => None,
        })
        .collect();
    let mut read: Vec<(i64, f32)> = pad
        .pitch_bends
        .iter()
        .map(|b| (frame(seconds_at_tick(spine, b.at).0), b.semitones))
        .collect();
    bends.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)));
    read.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)));
    assert_eq!(read.len(), bends.len());
    for (read, source) in read.iter().zip(&bends) {
        assert!((read.0 - source.0).abs() <= 1, "{read:?} vs {source:?}");
        assert!((read.1 - source.1).abs() <= 1e-3, "{read:?} vs {source:?}");
    }
    let pedal = pad.controls.iter().filter(|c| c.cc == 64).count();
    let performed_pedal = performed
        .extra_gestures
        .iter()
        .filter(|(_, k)| matches!(k, GestureKind::ControlChange { cc: 64, .. }))
        .count();
    assert_eq!(pedal, performed_pedal);
}

#[test]
fn keyswitches_are_reported_and_fail_strict() {
    let ws = compile(
        r#"piece ks_probe
meter 4/4
tempo 120bpm
key C major
form a:1

part keys in a : Poly {
  score {
    | c4:q@ks(24) e4:q g4:q c5:q |
  }
}

track keys_trk = keys -> synth.studio () -> master @ -3dB
"#,
    );
    let dir = tempfile::tempdir().unwrap();
    for name in ["ks.dawproject", "ks.mid"] {
        let out = dir.path().join(name);
        let result = if name.ends_with(".mid") {
            export_smf(
                &muz_perform::PerformancePlan::new(&ws, &ws.topology),
                &out,
                true,
            )
        } else {
            export_dawproject(
                &muz_perform::PerformancePlan::new(&ws, &ws.topology),
                &DawProjectOptions {
                    strict: true,
                    audio_stems: None,
                },
                &out,
            )
        };
        let Err(InterchangeError::StrictFidelityRejected(report)) = result else {
            panic!("{name}: strict export must reject a keyswitch");
        };
        assert!(
            report
                .non_exact()
                .iter()
                .any(|i| i.code == "gesture.keyswitch"
                    && i.node_path == "keys"
                    && i.severity == FidelitySeverity::Dropped),
            "{name}: {report:?}"
        );
        assert!(!out.exists());
    }
}

#[test]
fn smf_strict_is_satisfiable_and_the_graph_is_listed_outside_the_format() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("plain.mid");

    // Only a master bus: nothing to report at all.
    let empty = compile("piece empty\nmeter 4/4\ntempo 120bpm\nkey C major\nform a:2\n");
    let report = export_smf(
        &muz_perform::PerformancePlan::new(&empty, &empty.topology),
        &out,
        true,
    )
    .unwrap();
    assert!(
        report.issues.is_empty() && report.outside_format.is_empty(),
        "{report:?}"
    );

    // Default velocity and gate, swing, strum and a flam all survive strictly.
    let ws = compile(
        r#"piece plain
meter 4/4
tempo 96bpm
key C major
form a:2

part keys in a : Poly {
  score {
    | [c4 e4 g4]:e [d4 f4 a4]:e [e4 g4 b4]:e [f4 a4 c5]:e c4:q e4:q | * 2
  }
  with swing(60%), strum(up 9ms)
}

part perc in a : Poly {
  score {
    | r:q e3:q g3:q c4:q | * 2
  }
  with flam(offset = 20ms, vel = 50%)
}

track keys_trk = keys -> synth.studio () -> master @ -3dB
track perc_trk = perc -> synth.studio () -> [reverb()] -> master @ -6dB
"#,
    );
    let report = export_smf(
        &muz_perform::PerformancePlan::new(&ws, &ws.topology),
        &out,
        true,
    )
    .unwrap();
    assert!(report.passes_strict(), "{report:?}");
    let outside = |code: &str, path: &str| {
        report
            .outside_format
            .iter()
            .any(|i| i.code == code && i.node_path == path)
    };
    assert!(outside("graph.instrument", "keys_trk.instrument"));
    assert!(outside("graph.device", "keys_trk.out"));
    assert!(outside("graph.device", "perc_trk.reverb"));
    // The untouched master bus is structure, not a loss.
    assert!(
        !report
            .outside_format
            .iter()
            .any(|i| i.node_path == "master")
    );
}

#[test]
fn smf_reader_parses_exact_ticks_and_reports_damage() {
    use midly::{
        Format, Header, MetaMessage, MidiMessage, Smf, Timing, TrackEvent, TrackEventKind,
        num::{u4, u7, u15, u28},
    };
    let event = |delta: u32, kind| TrackEvent {
        delta: u28::new(delta),
        kind,
    };
    let midi = |message| TrackEventKind::Midi {
        channel: u4::new(2),
        message,
    };
    let mut smf = Smf::new(Header::new(
        Format::SingleTrack,
        Timing::Metrical(u15::new(480)),
    ));
    smf.tracks.push(vec![
        event(0, TrackEventKind::Meta(MetaMessage::TrackName(b"take"))),
        event(
            0,
            midi(MidiMessage::NoteOn {
                key: u7::new(60),
                vel: u7::new(127),
            }),
        ),
        // A triplet eighth later, held a dotted quarter.
        event(
            160,
            midi(MidiMessage::NoteOn {
                key: u7::new(64),
                vel: u7::new(64),
            }),
        ),
        event(
            320,
            midi(MidiMessage::NoteOff {
                key: u7::new(60),
                vel: u7::new(0),
            }),
        ),
        // Note-on with velocity zero is a note-off.
        event(
            400,
            midi(MidiMessage::NoteOn {
                key: u7::new(64),
                vel: u7::new(0),
            }),
        ),
        event(
            0,
            midi(MidiMessage::NoteOff {
                key: u7::new(70),
                vel: u7::new(0),
            }),
        ),
        event(
            0,
            midi(MidiMessage::NoteOn {
                key: u7::new(72),
                vel: u7::new(100),
            }),
        ),
        event(1, TrackEventKind::Meta(MetaMessage::EndOfTrack)),
    ]);
    let mut bytes = Vec::new();
    smf.write_std(&mut bytes).unwrap();
    let import = read_smf(&bytes).unwrap();
    assert_eq!(import.format, 0);
    let track = &import.tracks[0];
    assert_eq!(track.name.as_deref(), Some("take"));
    let beat = CANONICAL_PPQ;
    assert_eq!(
        track.notes[..2],
        [
            SmfNote {
                channel: 2,
                key: 60,
                velocity: 1.0,
                start: ScoreTick(0),
                end: ScoreTick(beat),
            },
            SmfNote {
                channel: 2,
                key: 64,
                velocity: 64.0 / 127.0,
                start: ScoreTick(beat / 3),
                end: ScoreTick(beat / 3 + beat * 3 / 2),
            },
        ]
    );
    let end = ScoreTick(beat * 881 / 480);
    assert_eq!(track.notes[2].end, end);
    assert!(import.issues.contains(&SmfReadIssue::OrphanNoteOff {
        track: 0,
        channel: 2,
        key: 70,
        at: ScoreTick(beat * 880 / 480),
    }));
    assert!(import.issues.contains(&SmfReadIssue::UnterminatedNote {
        track: 0,
        channel: 2,
        key: 72,
        start: ScoreTick(beat * 880 / 480),
    }));

    // A resolution that does not divide the canonical grid is reported.
    let mut odd = Smf::new(Header::new(
        Format::SingleTrack,
        Timing::Metrical(u15::new(7)),
    ));
    odd.tracks.push(vec![
        event(
            1,
            midi(MidiMessage::NoteOn {
                key: u7::new(60),
                vel: u7::new(90),
            }),
        ),
        event(
            1,
            midi(MidiMessage::NoteOff {
                key: u7::new(60),
                vel: u7::new(0),
            }),
        ),
        event(0, TrackEventKind::Meta(MetaMessage::EndOfTrack)),
    ]);
    let mut bytes = Vec::new();
    odd.write_std(&mut bytes).unwrap();
    let import = read_smf(&bytes).unwrap();
    assert_eq!(
        import.issues,
        vec![SmfReadIssue::InexactTicks {
            track: 0,
            first: 1,
            count: 3,
        }]
    );
    assert!(matches!(
        read_smf(b"not a midi file"),
        Err(SmfReadError::Malformed(_))
    ));
}

const ROUTED: &str = r#"piece routed
meter 4/4
tempo 120bpm
key C major
form a:2

part keys in a : Poly {
  score {
    | c4:q e4:q g4:q c5:q | * 2
  }
}

track keys_trk = keys -> synth.studio () -> master @ -3dB, pan = -0.35, sends = { verb_aux: -12dB }
bus verb_aux = [fx.reverb()] -> master @ -6dB
"#;

#[test]
fn dawproject_pans_once_and_exports_aux_sends() {
    let ws = compile(ROUTED);
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("routed.dawproject");
    let report = export_dawproject(
        &muz_perform::PerformancePlan::new(&ws, &ws.topology),
        &DawProjectOptions {
            strict: true,
            audio_stems: None,
        },
        &out,
    )
    .unwrap();
    assert!(report.non_exact().is_empty(), "{report:?}");

    let elements = project(&out);
    let track = elements
        .iter()
        .position(|(n, a)| n == "Track" && a["name"] == "keys_trk")
        .unwrap();
    let next_track = elements[track + 1..]
        .iter()
        .position(|(n, _)| n == "Track")
        .map_or(elements.len(), |i| i + track + 1);
    let channel = &elements[track..next_track];
    // The fader plugin pans; the channel stays centred.
    let pan = channel.iter().find(|(n, _)| n == "Pan").unwrap();
    assert_eq!(pan.1["value"], "0.5");
    assert!(channel.iter().any(|(n, a)| n == "RealParameter"
        && a["name"] == "pan"
        && (a["value"].parse::<f64>().unwrap() + 0.35).abs() < 1e-6));

    let send = channel.iter().position(|(n, _)| n == "Send").unwrap();
    let verb_channel = &elements
        .iter()
        .skip_while(|(n, a)| !(n == "Track" && a["name"] == "verb_aux"))
        .find(|(n, _)| n == "Channel")
        .unwrap()
        .1["id"];
    assert_eq!(channel[send].1["destination"], *verb_channel);
    assert_eq!(channel[send].1["type"], "post");
    let volume = channel[send..].iter().find(|(n, _)| n == "Volume").unwrap();
    assert_eq!(volume.1["value"], "-12");
}

#[test]
fn dawproject_references_external_plugins_and_lists_non_exact_issues() {
    let ws = compile(
        r#"piece ext
meter 4/4
tempo 120bpm
key C major
form a:2

part keys in a : Poly {
  score {
    | c4:q e4:q g4:q c5:q | * 2
  }
}
part bass in a : Mono {
  score {
    | c2:h g2:h | * 2
  }
}

track keys_trk = keys -> clap("/nonexistent/Fake.clap", {}) -> master @ -3dB
track bass_trk = bass -> synth.studio () -> [vst3("/nonexistent/FakeFx.vst3", {})] -> master @ -3dB
"#,
    );
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("ext.dawproject");
    let report = export_dawproject(
        &muz_perform::PerformancePlan::new(&ws, &ws.topology),
        &DawProjectOptions::default(),
        &out,
    )
    .unwrap();
    let non_exact: Vec<_> = report
        .non_exact()
        .into_iter()
        .map(|i| (i.code.as_str(), i.node_path.as_str(), i.severity))
        .collect();
    assert_eq!(
        non_exact,
        vec![
            (
                "device.external_reference_path",
                "keys_trk.instrument",
                FidelitySeverity::Approximated
            ),
            (
                "device.external_reference_path",
                "bass_trk./nonexistent/FakeFx.vst3",
                FidelitySeverity::Approximated
            ),
        ]
    );
    let elements = project(&out);
    assert!(elements.iter().any(|(n, a)| n == "ClapPlugin"
        && a["name"] == "keys_trk.instrument"
        && a["deviceID"] == "/nonexistent/Fake.clap"
        && a["deviceRole"] == "instrument"));
    assert!(elements.iter().any(|(n, a)| n == "Vst3Plugin"
        && a["deviceID"] == "/nonexistent/FakeFx.vst3"
        && a["deviceRole"] == "audioFX"));
}

#[test]
fn identical_devices_share_a_preset_named_for_the_complete_member() {
    use sha2::{Digest, Sha256};

    let ws = compile(PERFORMED);
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("shared.dawproject");
    export_dawproject(
        &muz_perform::PerformancePlan::new(&ws, &ws.topology),
        &DawProjectOptions::default(),
        &out,
    )
    .unwrap();
    let elements = project(&out);
    let states: Vec<_> = elements
        .iter()
        .filter(|(name, _)| name == "State")
        .map(|(_, attrs)| &attrs["path"])
        .collect();
    let unique: std::collections::BTreeSet<_> = states.iter().copied().collect();
    assert!(
        unique.len() < states.len(),
        "three matching synths share state"
    );
    let zip = zip::ZipArchive::new(std::fs::File::open(&out).unwrap()).unwrap();
    assert_eq!(
        zip.file_names()
            .filter(|path| path.starts_with("plugins/"))
            .count(),
        unique.len()
    );
    for path in unique {
        let bytes = read_entry(&out, path);
        assert_eq!(
            *path,
            format!("plugins/{:x}.clap-preset", Sha256::digest(&bytes))
        );
    }
}

#[test]
fn external_plugin_state_and_native_parameters_travel() {
    let mut ws = compile(ROUTED);
    let dir = tempfile::tempdir().unwrap();
    let state_file = dir.path().join("plugin.state");
    std::fs::write(&state_file, b"\x01raw-plugin-state").unwrap();
    let device = std::sync::Arc::make_mut(&mut ws.topology)
        .devices
        .iter_mut()
        .find(|d| d.path == "verb_aux.reverb")
        .unwrap();
    device.spec.category = DeviceCategory::ExternalPlugin;
    device.spec.type_id = "plugin.vendor.verb".into();
    device.spec.params.clear();
    device.param_values.clear();
    device.plugin_bundle_id = Some("org.example.verb".into());
    device.extra = Some(Box::new(DeviceExtraSpec {
        plugin_state_path: Some(state_file.to_string_lossy().into_owned()),
        clap_param_values: vec![(7, 0.25)],
        ..Default::default()
    }));
    let out = dir.path().join("state.dawproject");
    let report = export_dawproject(
        &muz_perform::PerformancePlan::new(&ws, &ws.topology),
        &DawProjectOptions {
            strict: true,
            audio_stems: None,
        },
        &out,
    )
    .unwrap();
    assert!(
        report
            .issues
            .iter()
            .any(|i| i.code == "device.external_plugin"
                && i.node_path == "verb_aux.reverb"
                && i.severity == FidelitySeverity::Exact)
    );
    let elements = project(&out);
    let plugin = elements
        .iter()
        .position(|(n, a)| n == "ClapPlugin" && a["name"] == "verb_aux.reverb")
        .unwrap();
    assert_eq!(elements[plugin].1["deviceID"], "org.example.verb");
    let param = &elements[plugin + 2].1;
    assert_eq!(
        (param["parameterID"].as_str(), param["value"].as_str()),
        ("7", "0.25")
    );
    let state = elements[plugin..]
        .iter()
        .find(|(n, _)| n == "State")
        .unwrap();
    // Independent byte fixture from the observed Bitwig preset layout.
    let preset = b"clap\0\0\0\x10org.example.verb\x01raw-plugin-state";
    assert_eq!(read_entry(&out, &state.1["path"]), preset);

    // A preset saved by the host should travel unchanged, with one header.
    std::fs::write(&state_file, preset).unwrap();
    let strict = DawProjectOptions {
        strict: true,
        audio_stems: None,
    };
    let plan = muz_perform::PerformancePlan::new(&ws, &ws.topology);
    export_dawproject(&plan, &strict, &out).unwrap();
    assert_eq!(read_entry(&out, &state.1["path"]), preset);
    for (bad, code) in [
        (
            &b"clap\0\0\0\x05other\xff"[..],
            "device.external_state_id_mismatch",
        ),
        (b"clap\0\0\0\x10short", "device.external_state_malformed"),
    ] {
        std::fs::write(&state_file, bad).unwrap();
        let Err(InterchangeError::StrictFidelityRejected(report)) =
            export_dawproject(&plan, &strict, &out)
        else {
            panic!("bad preset passed strict export");
        };
        assert!(report.non_exact().iter().any(|i| i.code == code));
        assert_eq!(read_entry(&out, &state.1["path"]), preset);
    }

    // A changed state on the same node must miss the host's old file cache.
    std::fs::write(&state_file, b"different state").unwrap();
    export_dawproject(&plan, &strict, &out).unwrap();
    assert!(
        !project(&out)
            .iter()
            .any(|(name, attrs)| name == "State" && attrs["path"] == state.1["path"])
    );

    // A missing state file is a reported loss, not a silent default.
    std::fs::remove_file(&state_file).unwrap();
    let Err(InterchangeError::StrictFidelityRejected(report)) = export_dawproject(
        &muz_perform::PerformancePlan::new(&ws, &ws.topology),
        &DawProjectOptions {
            strict: true,
            audio_stems: None,
        },
        &out,
    ) else {
        panic!("strict export must reject an unreadable plugin state");
    };
    assert!(
        report
            .non_exact()
            .iter()
            .any(|i| i.code == "device.external_state_unreadable")
    );

    // VST3 keeps its own file format and uses the same naming rule.
    use sha2::{Digest, Sha256};
    let device = std::sync::Arc::make_mut(&mut ws.topology)
        .devices
        .iter_mut()
        .find(|d| d.path == "verb_aux.reverb")
        .unwrap();
    device.spec.type_id = "vst3:example".into();
    let vst = b"VST3opaque";
    std::fs::write(&state_file, vst).unwrap();
    export_dawproject(
        &muz_perform::PerformancePlan::new(&ws, &ws.topology),
        &strict,
        &out,
    )
    .unwrap();
    let vst_path = format!("plugins/{:x}.vstpreset", Sha256::digest(vst));
    assert!(
        project(&out)
            .iter()
            .any(|(n, a)| n == "State" && a["path"] == vst_path)
    );
    assert_eq!(read_entry(&out, &vst_path), vst);
}

#[test]
fn dawproject_embeds_stems_and_multi_point_automation() {
    let mut ws = compile(ROUTED);
    let node = ws
        .topology
        .devices
        .iter()
        .find(|d| d.path == "keys_trk.instrument")
        .unwrap()
        .node_id;
    let beat = CANONICAL_PPQ;
    std::sync::Arc::make_mut(&mut ws.topology)
        .automations
        .push(AutomationSegment {
            target_node: node,
            node_path: "keys_trk.instrument".into(),
            param: ParamIdx(1),
            span: TickSpan {
                start: ScoreTick(0),
                end: ScoreTick(4 * beat),
            },
            from_value: 400.0,
            to_value: 2400.0,
            smooth: false,
            waypoints: vec![
                (ScoreTick(0), 400.0, true),
                (ScoreTick(beat), 1600.0, false),
                (ScoreTick(2 * beat), 900.0, true),
                (ScoreTick(4 * beat), 2400.0, false),
            ],
        });
    let stems = AudioStems::from([("keys_trk".to_owned(), (48_000, vec![0.5; 8], vec![0.5; 8]))]);
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("stems.dawproject");
    export_dawproject(
        &muz_perform::PerformancePlan::new(&ws, &ws.topology),
        &DawProjectOptions {
            strict: false,
            audio_stems: Some(&stems),
        },
        &out,
    )
    .unwrap();
    assert!(!read_entry(&out, "audio/keys_trk.wav").is_empty());

    let elements = project(&out);
    let points = X_interchange_automation::cutoff_points(&elements);
    let expected = [
        ("0", 400., "linear"),
        ("1", 1600., "hold"),
        ("2", 900., "linear"),
        ("4", 2400., "hold"),
    ];
    assert_eq!(points.len(), expected.len());
    for ((time, value, mode), (beat, hz, interpolation)) in points.into_iter().zip(expected) {
        assert_eq!((time, mode), (beat, interpolation));
        assert_eq!(value.parse::<f64>().unwrap(), (hz - 20.) / 19_980.);
    }
}

#[test]
fn both_editable_formats_use_one_generic_performance_across_layers() {
    let dir = tempfile::tempdir().unwrap();
    for tracks in [
        [
            "track keys = lead -> synth.studio() -> master",
            "track bow = lead -> synth.string_instrument() -> master",
        ],
        [
            "track bow = lead -> synth.string_instrument() -> master",
            "track keys = lead -> synth.studio() -> master",
        ],
    ] {
        let ws = compile(&format!(
            "piece layers\nmeter 4/4\ntempo 120bpm\nform a:1\npart lead in a : Poly {{\n score {{ | [g3 d4 a4]:h e5:h | }}\n with strum(down 10ms)\n}}\n{}\n",
            tracks.join("\n")
        ));
        let plan = muz_perform::PerformancePlan::new(&ws, &ws.topology);
        let midi = dir.path().join("layers.mid");
        let daw = dir.path().join("layers.dawproject");
        export_smf(&plan, &midi, false).unwrap();
        export_dawproject(&plan, &DawProjectOptions::default(), &daw).unwrap();
        assert_eq!(plan.lowering_count(), 1);
        let smf = read_smf_file(&midi).unwrap();
        let xml = project(&daw);
        let generic = plan.generic("lead").unwrap().performed().unwrap().tones[0]
            .release
            .0;
        let bowed = plan.track("bow").unwrap().performed().unwrap().tones[0]
            .release
            .0;
        assert!(bowed < generic);
        for id in ["keys", "bow"] {
            let track = smf
                .tracks
                .iter()
                .find(|t| t.name.as_deref() == Some(id))
                .unwrap();
            let end = track.notes.iter().map(|n| n.end).min().unwrap();
            assert!((seconds_at_tick(&ws.topology.spine, end).0 - generic).abs() < 1.0 / 48000.0);
            let end = track_lane_elements(&xml, id)
                .into_iter()
                .filter(|(n, _)| n == "Note")
                .map(|(_, a)| {
                    a["time"].parse::<f64>().unwrap() + a["duration"].parse::<f64>().unwrap()
                })
                .min_by(f64::total_cmp)
                .unwrap();
            assert!((beats_to_seconds(&ws.topology.spine, end) - generic).abs() < 2e-6);
        }
    }
}
