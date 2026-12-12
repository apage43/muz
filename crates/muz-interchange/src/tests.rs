use super::*;
use midly::{Format, MetaMessage, MidiMessage, Smf, Timing, TrackEventKind};
use muz_score::{
    CompiledWorkspace, PartScore, PitchSpec, ScoreEvent, ToneAtom, compile_source_str,
};
use muz_types::*;
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
};

const BAND: &str = r#"piece bundle_demo
meter 4/4, chorus#1: 7/8
tempo 120bpm, chorus#1: 96bpm
key E minor
form verse:2 chorus:2

harmony verse = | Em7 | Cmaj7 |
harmony chorus = | G | D |

part lead in verse : Poly {
  score {
    | [e4~>f#4 g4~>a4]:h@glide(38ms) [b4 d5]:h | [g4 b4]:w |
  }
  with strum(down 4ms), gate(90%)
}

part bass in verse : Mono {
  score {
    | e2:h g2:h | c2:w |
  }
}

part kit in verse : Drums {
  drums {
    | kick: x . . . x . . . | snare: . . x . . . x . | * 2
  }
}

track lead_trk = lead -> synth.studio(cutoff = 1800Hz) -> [hp(85Hz), amp.crunch(gain = 42%)] -> band @ -4.5dB
track bass_trk = bass -> synth.studio(cutoff = 900Hz) -> master @ -3.0dB
track drum_trk = kit -> synth.drums() -> band @ -1.5dB
bus band = [comp(ratio = 2.0)] -> master @ -1.0dB

automate lead_trk.amp.drive in verse#1 [bars 1..2]: 0.2 -> 0.6 smooth
"#;

fn band() -> CompiledWorkspace {
    compile_source_str("bundle_demo.mz", BAND).expect("fixture compiles")
}

pub(crate) fn read_entry(path: &std::path::Path, name: &str) -> Vec<u8> {
    let mut archive = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
    let mut bytes = Vec::new();
    archive
        .by_name(name)
        .unwrap()
        .read_to_end(&mut bytes)
        .unwrap();
    bytes
}

/// Checks tag balance and returns `(element name, attributes)` in order.
pub(crate) fn parse_xml(text: &str) -> Vec<(String, BTreeMap<String, String>)> {
    let mut stack = Vec::new();
    let mut elements = Vec::new();
    let mut rest = text;
    while let Some(open) = rest.find('<') {
        let close = open + rest[open..].find('>').expect("unterminated tag");
        let tag = &rest[open + 1..close];
        rest = &rest[close + 1..];
        if tag.starts_with('?') {
            continue;
        }
        if let Some(name) = tag.strip_prefix('/') {
            assert_eq!(stack.pop().as_deref(), Some(name), "mismatched close tag");
            continue;
        }
        let empty = tag.ends_with('/');
        let tag = tag.trim_end_matches('/');
        let (name, mut attrs) = tag.split_once(' ').unwrap_or((tag, ""));
        let mut map = BTreeMap::new();
        while let Some((key, tail)) = attrs.split_once("=\"") {
            let (value, tail) = tail.split_once('"').expect("unterminated attribute");
            assert!(map.insert(key.trim().into(), value.into()).is_none());
            attrs = tail;
        }
        assert!(attrs.trim().is_empty());
        elements.push((name.to_owned(), map));
        if !empty {
            stack.push(name.to_owned());
        }
    }
    assert!(stack.is_empty(), "unclosed elements: {stack:?}");
    elements
}

#[test]
fn device_state_roundtrips_losslessly() {
    let params = ["gain_db", "cutoff_hz"]
        .iter()
        .enumerate()
        .map(|(i, id)| ParamSpec {
            domain: Default::default(),
            index: ParamIdx(i as u16),
            id: (*id).into(),
            label: (*id).into(),
            scale: ParamScale::Linear {
                min: -96.,
                max: 20_000.,
            },
            default_value: 0.1,
            automatable: true,
            per_voice: false,
        })
        .collect();
    let blank = DeviceInstanceSpec {
        node_id: NodeId(7),
        path: "lead.instrument".into(),
        spec: DeviceSpec {
            type_id: "patch.glass".into(),
            category: DeviceCategory::Instrument,
            audio_in_channels: 0,
            audio_out_channels: 2,
            sidechain_in_channels: 0,
            params,
            supports_exact_checkpoint: true,
        },
        param_values: Vec::new(),
        voice_mode: VoiceMode::Poly,
        patch: None,
        asset_path: None,
        plugin_bundle_id: None,
        extra: None,
    };
    let mut source = blank.clone();
    source.param_values = vec![
        (ParamIdx(1), 5.),
        (ParamIdx(1), 1800.7),
        (ParamIdx(0), f32::NAN),
    ];
    source.voice_mode = VoiceMode::Vocal {
        voice: "alto <\"&>".into(),
        mode: VocalMode::Melody,
    };
    source.patch = Some(PatchProgram {
        name: "glass".into(),
        state_f32_slots: 1,
        delay_line_slots: 0,
        ops: vec![
            PatchOp::NoteFreq,
            PatchOp::Const(0.3),
            PatchOp::OscSaw {
                state_slot: 0,
                freq: 0,
            },
        ],
        out_left: 2,
        out_right: 2,
        ..PatchProgram::default()
    });
    source.asset_path = Some("pack/sample.sfz".into());

    let state = DeviceState::from_instance(&source);
    assert_eq!(
        state.params,
        vec![(0, "gain_db".into(), 0.1), (1, "cutoff_hz".into(), 1800.7)]
    );
    let json = state.to_json().unwrap();
    assert_eq!(json, state.to_json().unwrap());
    assert_eq!(DeviceState::from_json(&json).unwrap(), state);
    let chunk = state.to_chunk().unwrap();
    assert_eq!(DeviceState::from_chunk(&chunk).unwrap(), state);
    assert_eq!(
        DeviceState::from_base64(&state.to_base64().unwrap()).unwrap(),
        state
    );

    let mut applied = blank.clone();
    state.apply_to_instance(&mut applied).unwrap();
    assert_eq!(DeviceState::from_instance(&applied), state);

    // Indices are authoritative even when the target schema names them differently.
    let mut renamed = blank.clone();
    renamed.spec.params[0].id = "other".into();
    state.apply_to_instance(&mut renamed).unwrap();
    assert_eq!(
        renamed.param_values,
        vec![(ParamIdx(0), 0.1), (ParamIdx(1), 1800.7)]
    );

    for cut in 0..chunk.len() {
        assert!(DeviceState::from_chunk(&chunk[..cut]).is_err());
    }
    let mut longer = chunk.clone();
    longer.push(0);
    assert_eq!(
        DeviceState::from_chunk(&longer),
        Err(DeviceStateError::TrailingBytes)
    );
    assert_eq!(
        DeviceState::from_chunk_prefix(&longer).unwrap().1,
        chunk.len()
    );
    let mut future = chunk.clone();
    future[4] = 9;
    assert_eq!(
        DeviceState::from_chunk(&future),
        Err(DeviceStateError::UnsupportedVersion { found: 9 })
    );
    let mut wrong = blank;
    wrong.spec.type_id = "fx.gain".into();
    let before = wrong.clone();
    assert!(matches!(
        state.apply_to_instance(&mut wrong),
        Err(DeviceStateError::TypeMismatch { .. })
    ));
    assert_eq!(wrong, before);
}

#[test]
fn strict_dawproject_bundle_for_multi_track_piece() {
    let ws = band();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("demo.dawproject");
    let stems = BTreeMap::from([(
        "bass_trk".to_owned(),
        (48_000_u32, vec![0.25_f32; 480], vec![-0.25_f32; 480]),
    )]);
    // The lead's timed glides reach its synth inside Muz2.clap as the host's
    // stepped tuning values, not as the renderer's glide; and the plugin
    // glides the host's automated drive values (the live policy) where the
    // render applies automation exactly.
    let Err(InterchangeError::StrictFidelityRejected(rejected)) = export_dawproject(
        &muz_perform::PerformancePlan::new(&ws, &ws.topology),
        &DawProjectOptions {
            strict: true,
            audio_stems: Some(&stems),
        },
        &out,
    ) else {
        panic!("strict export must reject the glides");
    };
    let losses: Vec<_> = rejected
        .non_exact()
        .iter()
        .map(|i| (i.code.as_str(), i.node_path.as_str()))
        .collect();
    assert_eq!(
        losses,
        [
            ("note.glide_mapped", "lead"),
            ("automation.host_smoothed", "lead_trk.amp.drive"),
        ]
    );
    assert!(!out.exists());
    let report = export_dawproject(
        &muz_perform::PerformancePlan::new(&ws, &ws.topology),
        &DawProjectOptions {
            strict: false,
            audio_stems: Some(&stems),
        },
        &out,
    )
    .unwrap();
    assert_eq!(report, rejected);
    assert_eq!(report.issues.len(), ws.topology.devices.len() + 2);

    let metadata = String::from_utf8(read_entry(&out, "metadata.xml")).unwrap();
    parse_xml(&metadata);
    assert!(metadata.contains("<Title>bundle_demo</Title>"));
    assert!(metadata.contains("<Application name=\"mz\" version=\"0.2.0\"/>"));

    let project = String::from_utf8(read_entry(&out, "project.xml")).unwrap();
    let elements = parse_xml(&project);
    assert_eq!(elements[0].0, "Project");
    assert_eq!(elements[0].1["version"], "1.0");
    let count = |name: &str| elements.iter().filter(|e| e.0 == name).count();
    // Three note tracks, two buses and one stem track.
    assert_eq!(count("Track"), 6);
    assert_eq!(count("Channel"), 6);
    assert_eq!(count("ClapPlugin"), ws.topology.devices.len());
    assert_eq!(count("Marker"), 2);
    assert_eq!(count("TimeSignaturePoint"), 2);
    assert!(count("Note") > 8);

    let mut ids = BTreeSet::new();
    for (_, attrs) in &elements {
        if let Some(id) = attrs.get("id") {
            assert!(ids.insert(id.clone()), "duplicate id {id}");
        }
    }
    for (_, attrs) in &elements {
        for key in ["destination", "track", "parameter"] {
            if let Some(target) = attrs.get(key) {
                assert!(ids.contains(target), "dangling {key} {target}");
            }
        }
    }

    // The `.mz` automation becomes a ramp aimed at the plugin parameter.
    let automation = &ws.topology.automations[0];
    let amp = elements
        .iter()
        .position(|(n, a)| n == "ClapPlugin" && a["name"] == "lead_trk.amp_crunch")
        .unwrap();
    let wanted = automation.param.0.to_string();
    let target = &elements[amp..]
        .iter()
        .find(|(n, a)| n == "RealParameter" && a["parameterID"] == wanted)
        .unwrap()
        .1["id"];
    let lane = elements
        .iter()
        .position(|(n, a)| n == "Target" && a.get("parameter") == Some(target))
        .expect("automation lane");
    let ramp = elements[lane + 1..]
        .iter()
        .find(|(n, a)| n == "RealPoint" && a["interpolation"] == "linear")
        .expect("ramp start");
    assert_eq!(ramp.1["time"], "0");

    let lead_track = elements
        .iter()
        .position(|(n, a)| n == "Track" && a["name"] == "lead_trk")
        .unwrap();
    let lead_out = elements[lead_track..]
        .iter()
        .position(|(n, a)| n == "ClapPlugin" && a["name"] == "lead_trk.out")
        .unwrap()
        + lead_track;
    let lead_volume = elements[lead_out..]
        .iter()
        .position(|(n, _)| n == "Volume")
        .unwrap()
        + lead_out;
    // The post-insert fader carries the track gain once, in dB.
    assert!(elements[lead_out..lead_volume].iter().any(|(n, a)| {
        n == "RealParameter"
            && a["parameterID"] == "0"
            && a["unit"] == "decibel"
            && a["value"] == "-4.5"
    }));
    assert_eq!(elements[lead_volume].1["value"], "0");

    let masters: Vec<_> = elements
        .iter()
        .filter(|(n, a)| n == "Channel" && a["role"] == "master")
        .collect();
    assert_eq!(masters.len(), 1);
    assert!(!masters[0].1.contains_key("destination"));

    // Every plugin carries the same state inline and as a preset file.
    let plugins: Vec<_> = elements.iter().filter(|e| e.0 == "ClapPlugin").collect();
    let presets: Vec<_> = elements.iter().filter(|e| e.0 == "State").collect();
    assert_eq!(plugins.len(), presets.len());
    for ((_, plugin), (_, preset)) in plugins.iter().zip(&presets) {
        let device = ws
            .topology
            .devices
            .iter()
            .find(|d| d.path == plugin["name"])
            .unwrap();
        let expected = DeviceState::from_instance(device);
        let inline = plugin["comment"]
            .strip_prefix(dawproject::STATE_COMMENT_PREFIX)
            .unwrap();
        assert_eq!(DeviceState::from_base64(inline).unwrap(), expected);
        let file = read_entry(&out, &preset["path"]);
        let (preset_id, chunk) = muz_proto::clap_preset::decode(&file).unwrap();
        assert_eq!(preset_id, plugin["deviceID"]);
        assert_eq!(chunk, expected.to_chunk().unwrap());
        assert_eq!(DeviceState::from_chunk(chunk).unwrap(), expected);
        let id = if device.spec.category == DeviceCategory::Instrument {
            MUZ2_INSTRUMENT_PLUGIN_ID
        } else {
            MUZ2_FX_PLUGIN_ID
        };
        assert_eq!(plugin["deviceID"], id);
    }

    // The tied chord glides inside held notes as per-note pitch expression.
    assert!(project.contains("<Target expression=\"transpose\"/>"));
    assert!(project.contains("value=\"2\" interpolation=\"hold\""));
    assert!(project.contains("File path=\"audio/bass_trk.wav\""));
    let wav = read_entry(&out, "audio/bass_trk.wav");
    let mut reader = hound::WavReader::new(wav.as_slice()).unwrap();
    assert_eq!(reader.spec().channels, 2);
    assert_eq!(reader.samples::<f32>().next().unwrap().unwrap(), 0.25);

    // Reproducible bytes.
    let again = dir.path().join("again.dawproject");
    export_dawproject(
        &muz_perform::PerformancePlan::new(&ws, &ws.topology),
        &DawProjectOptions {
            strict: false,
            audio_stems: Some(&stems),
        },
        &again,
    )
    .unwrap();
    assert_eq!(std::fs::read(out).unwrap(), std::fs::read(again).unwrap());
}

#[test]
fn strict_dawproject_rejects_genuine_losses_without_writing() {
    let mut ws = band();
    let bass = ws
        .topology
        .devices
        .iter()
        .position(|d| d.path == "bass_trk.instrument")
        .unwrap();
    std::sync::Arc::make_mut(&mut ws.topology).devices[bass].plugin_bundle_id =
        Some("vendor.external".into());
    let (from, to) = (
        ws.topology.devices[0].node_id,
        ws.topology.tracks[0].insert_nodes[0],
    );
    std::sync::Arc::make_mut(&mut ws.topology)
        .edges
        .push(AudioEdge {
            from,
            to,
            gain_db: -6.,
            is_sidechain: true,
        });
    std::sync::Arc::make_mut(&mut ws.topology).spine.sections[1].tempo = TempoCurve::LinearRamp {
        start_bpm: 120.,
        end_bpm: 90.,
    };
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("lossy.dawproject");
    let Err(InterchangeError::StrictFidelityRejected(rejected)) = export_dawproject(
        &muz_perform::PerformancePlan::new(&ws, &ws.topology),
        &DawProjectOptions {
            strict: true,
            audio_stems: None,
        },
        &out,
    ) else {
        panic!("strict export must reject");
    };
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    let has = |code: &str, severity| {
        rejected
            .issues
            .iter()
            .any(|i| i.code == code && i.severity == severity)
    };
    assert!(has(
        "device.external_params_unresolved",
        FidelitySeverity::Approximated
    ));
    assert!(has("edge.sidechain", FidelitySeverity::Dropped));
    assert!(has("transport.tempo_ramp", FidelitySeverity::Approximated));

    let report = export_dawproject(
        &muz_perform::PerformancePlan::new(&ws, &ws.topology),
        &DawProjectOptions::default(),
        &out,
    )
    .unwrap();
    assert_eq!(report, rejected);
    parse_xml(&String::from_utf8(read_entry(&out, "project.xml")).unwrap());
}

const BEAT: i64 = CANONICAL_PPQ;

fn tone(id: u64, pitch: f64, tie: Option<u64>) -> ToneAtom {
    ToneAtom {
        id: DefId(id),
        pitch: PitchSpec::Midi(pitch),
        velocity: 100. / 127.,
        tie_from: tie.map(|prev| TieFrom {
            prev_tone: DefId(prev),
            glide: Seconds(0.25),
        }),
    }
}

fn voicing(id: u64, beat: i64, tones: Vec<ToneAtom>) -> ScoreEvent {
    ScoreEvent::Voicing {
        voicing_id: DefId(id),
        at: ScoreTick(beat * BEAT),
        dur: ScoreTick(BEAT),
        tones,
        gate: 1.,
    }
}

fn bare_session(events: Vec<ScoreEvent>) -> (SessionTopology, CompiledWorkspace) {
    let topology = SessionTopology {
        piece_name: "bare".into(),
        spine: FormSpine {
            sections: vec![SectionSpine {
                id: "a".into(),
                span: TickSpan {
                    start: ScoreTick(0),
                    end: ScoreTick(BEAT * 4),
                },
                meter: Meter { beats: 4, unit: 4 },
                tempo: TempoCurve::ConstantBpm(120.),
                harmony: Vec::new(),
                meter_changes: Vec::new(),
            }],
            ..Default::default()
        },
        ..Default::default()
    };
    let part = PartScore {
        part_id: "keys".into(),
        events,
        syllables: Vec::new(),
    };
    let mut ws =
        compile_source_str("bare.mz", "piece bare\nmeter 4/4\ntempo 120bpm\nform a:1\n").unwrap();
    ws.parts.insert(
        "keys".into(),
        muz_score::CompiledPart::from_score(part, muz_types::VoiceMode::Poly).into(),
    );
    ws.topology = topology.clone().into();
    (topology, ws)
}

/// `(tick, is_on, key)` for every note message in a track.
fn note_messages(smf: &Smf<'_>, track: usize) -> Vec<(u32, bool, u8)> {
    let mut now = 0;
    let mut out = Vec::new();
    for event in &smf.tracks[track] {
        now += event.delta.as_int();
        if let TrackEventKind::Midi { message, .. } = event.kind {
            match message {
                MidiMessage::NoteOn { key, .. } => out.push((now, true, key.as_int())),
                MidiMessage::NoteOff { key, .. } => out.push((now, false, key.as_int())),
                _ => {}
            }
        }
    }
    out
}

#[test]
fn smf_flags_chord_glides_and_strict_rejects_them() {
    let (topology, ws) = bare_session(vec![
        voicing(10, 0, vec![tone(1, 60., None), tone(2, 64., None)]),
        voicing(11, 1, vec![tone(3, 62., Some(1)), tone(4, 65., Some(2))]),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("glide.mid");
    let Err(InterchangeError::StrictFidelityRejected(report)) = export_smf(
        &muz_perform::PerformancePlan::new(&ws, &topology),
        &out,
        true,
    ) else {
        panic!("strict export must reject glides");
    };
    assert!(!out.exists());
    assert_eq!(report.issues.len(), 1, "{report:?}");
    assert_eq!(report.issues[0].code, "note.tie_glide");
    assert_eq!(report.issues[0].severity, FidelitySeverity::Approximated);

    assert_eq!(
        export_smf(
            &muz_perform::PerformancePlan::new(&ws, &topology),
            &out,
            false
        )
        .unwrap(),
        report
    );
    let bytes = std::fs::read(&out).unwrap();
    let smf = Smf::parse(&bytes).unwrap();
    assert_eq!(smf.header.format, Format::Parallel);
    assert_eq!(
        smf.header.timing,
        Timing::Metrical(SMF_TICKS_PER_BEAT.into())
    );
    assert_eq!(smf.tracks.len(), 2);
    assert!(smf.tracks[0].iter().any(|e| matches!(
        e.kind,
        TrackEventKind::Meta(MetaMessage::Tempo(t)) if t.as_int() == 500_000
    )));
    assert!(smf.tracks[0].iter().any(|e| matches!(
        e.kind,
        TrackEventKind::Meta(MetaMessage::TimeSignature(4, 2, 24, 8))
    )));
    assert_eq!(
        note_messages(&smf, 1),
        vec![
            (0, true, 60),
            (0, true, 64),
            (30_000, false, 60),
            (30_000, false, 64),
            (30_000, true, 62),
            (30_000, true, 65),
            (60_000, false, 62),
            (60_000, false, 65),
        ]
    );
}

#[test]
fn smf_strict_accepts_lossless_scores_and_reports_microtones_and_graphs() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("plain.mid");
    // A same-pitch tie is a plain sustain.
    let (topology, ws) = bare_session(vec![
        voicing(10, 0, vec![tone(1, 60., None)]),
        voicing(11, 1, vec![tone(2, 60., Some(1))]),
    ]);
    assert!(
        export_smf(
            &muz_perform::PerformancePlan::new(&ws, &topology),
            &out,
            true
        )
        .unwrap()
        .passes_strict()
    );
    let bytes = std::fs::read(&out).unwrap();
    assert_eq!(
        note_messages(&Smf::parse(&bytes).unwrap(), 1),
        vec![(0, true, 60), (60_000, false, 60)]
    );

    let (_, microtonal) = bare_session(vec![voicing(10, 0, vec![tone(1, 60.5, None)])]);
    assert!(matches!(
        export_smf(&muz_perform::PerformancePlan::new(&microtonal, &topology),  &out, true),
        Err(InterchangeError::StrictFidelityRejected(r))
            if r.issues.iter().any(|i| i.code == "note.microtonal")
    ));
    // A rejected export leaves the previous file intact.
    assert_eq!(std::fs::read(&out).unwrap(), bytes);

    let ws = band();
    let report = export_smf(
        &muz_perform::PerformancePlan::new(&ws, &ws.topology),
        &out,
        false,
    )
    .unwrap();
    // The glides are performance losses; the graph is outside the format.
    assert!(!report.passes_strict());
    assert!(report.issues.iter().any(|i| i.code == "note.tie_glide"));
    assert!(report.issues.iter().all(|i| !i.code.starts_with("graph.")));
    assert!(
        report
            .outside_format
            .iter()
            .any(|i| i.code == "graph.instrument" && i.node_path == "lead_trk.instrument")
    );
    let bytes = std::fs::read(&out).unwrap();
    assert_eq!(Smf::parse(&bytes).unwrap().tracks.len(), 4);
}

#[test]
fn interrupted_glides_continue_from_the_reached_pitch() {
    // 0.25 s glides are half a beat; the second tie lands a quarter beat in.
    let mut events = vec![
        voicing(10, 0, vec![tone(1, 60., None)]),
        voicing(11, 1, vec![tone(2, 64., Some(1))]),
        voicing(12, 2, vec![tone(3, 59., Some(2))]),
    ];
    let ScoreEvent::Voicing { at, .. } = &mut events[2];
    *at = ScoreTick(BEAT + BEAT / 4);
    let (mut topology, ws) = bare_session(events);
    topology.tracks.push(TrackBinding {
        track_id: "keys_trk".into(),
        part_id: Some("keys".into()),
        instrument_node: None,
        insert_nodes: Vec::new(),
        output_bus: "master".into(),
        send_gain_db: 0.,
        pan: 0.,
        solo: false,
        extra_sends: Vec::new(),
    });
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("glide.dawproject");
    export_dawproject(
        &muz_perform::PerformancePlan::new(&ws, &topology),
        &DawProjectOptions {
            strict: true,
            audio_stems: None,
        },
        &out,
    )
    .unwrap();
    let project = String::from_utf8(read_entry(&out, "project.xml")).unwrap();
    let points: Vec<(String, String, String)> = parse_xml(&project)
        .into_iter()
        .filter(|(name, a)| name == "RealPoint" && a["value"] != "120")
        .map(|(_, a)| {
            (
                a["time"].clone(),
                a["value"].clone(),
                a["interpolation"].clone(),
            )
        })
        .collect();
    let expected = [
        ("0", "0", "hold"),
        ("1", "0", "linear"),
        ("1.25", "2", "linear"),
        ("1.75", "-1", "hold"),
    ];
    assert_eq!(
        points,
        expected.map(|(t, v, i)| (t.to_owned(), v.to_owned(), i.to_owned()))
    );
}

#[test]
fn every_native_slot_survives_device_state_and_recovers_the_catalogue_units() {
    for device in muz_types::BUILTIN_DEVICES {
        let mut instance = DeviceInstanceSpec {
            node_id: NodeId(1),
            path: "test.instrument".into(),
            spec: device.spec(),
            param_values: vec![],
            voice_mode: VoiceMode::Poly,
            patch: None,
            asset_path: None,
            plugin_bundle_id: None,
            extra: None,
        };
        if device.type_id == "fx.pitch_shift" {
            instance.param_values.push((ParamIdx(1), 20.0));
        }
        let state = DeviceState::from_instance(&instance);
        let loaded = DeviceState::from_chunk(&state.to_chunk().unwrap()).unwrap();
        let hosted = loaded.host_spec(device.audio_in_channels() == 0);
        assert_eq!(hosted.params, instance.spec.params);
        instance.param_values.clear();
        loaded.apply_to_instance(&mut instance).unwrap();
        for p in &hosted.params {
            let native = instance
                .param_values
                .iter()
                .find(|(idx, _)| *idx == p.index)
                .unwrap()
                .1;
            let expected = if device.type_id == "fx.pitch_shift" && p.index == ParamIdx(1) {
                20.0
            } else {
                p.default_value
            };
            assert_eq!(native, expected);
            let canonical = Some(p.domain.storage.canonical());
            let v = p
                .domain
                .from_storage(native.into(), canonical, None)
                .unwrap();
            assert_eq!(
                p.domain.to_storage(v, canonical, None).unwrap() as f32,
                expected
            );
        }
    }
}
