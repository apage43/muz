//! Check-rule evaluation: written comparators, totality, unresolved targets,
//! sampler zone checks, scopes, reference signals and assertion metrics.

use super::*;
use muz_perform::lower_part;
use muz_score::{PitchSpec, ScoreEvent, ToneAtom};
use muz_types::{
    BusBinding, ByteSpan, CANONICAL_PPQ, DefId, DeviceCategory, DeviceExtraSpec,
    DeviceInstanceSpec, DeviceSpec, GateCompareOp, GateComparison, GateScope, Meter, NodeId,
    SampleZoneSpec, ScoreTick, SectionSpine, TempoCurve, TickSpan, TieFrom, VoiceMode,
};
use std::f64::consts::TAU;

const RATE: u32 = 48_000;

fn sine(hz: f64, amplitude: f64, frames: usize) -> Vec<f32> {
    (0..frames)
        .map(|i| (amplitude * (TAU * hz * i as f64 / f64::from(RATE)).sin()) as f32)
        .collect()
}

fn find<'a>(metrics: &'a [GateMetric], id: &str, target: &str) -> &'a GateMetric {
    metrics
        .iter()
        .find(|m| m.gate_id == id && m.target == target)
        .unwrap_or_else(|| panic!("no `{id}` metric for `{target}` in {metrics:#?}"))
}

fn reason(metric: &GateMetric) -> Option<GateUnevaluated> {
    match metric.detail {
        Some(GateDetail::Unevaluated(reason)) => Some(reason),
        _ => None,
    }
}

/// One 16-beat section at 60 bpm: a beat is a second.
fn spine() -> FormSpine {
    FormSpine {
        sections: vec![SectionSpine {
            id: "verse#1".into(),
            span: TickSpan {
                start: ScoreTick(0),
                end: ScoreTick(CANONICAL_PPQ * 16),
            },
            meter: Meter { beats: 4, unit: 4 },
            tempo: TempoCurve::ConstantBpm(60.0),
            harmony: Vec::new(),
            meter_changes: Vec::new(),
        }],
        ..FormSpine::default()
    }
}

/// A part of single notes `(start beat, length in beats, midi pitch)`.
fn part(id: &str, notes: &[(f64, f64, f64)]) -> PartScore {
    PartScore {
        part_id: id.into(),
        events: notes
            .iter()
            .enumerate()
            .map(|(i, &(at, dur, pitch))| ScoreEvent::Voicing {
                voicing_id: DefId(i as u64 + 1),
                at: ScoreTick((at * CANONICAL_PPQ as f64) as i64),
                dur: ScoreTick((dur * CANONICAL_PPQ as f64) as i64),
                tones: vec![ToneAtom {
                    id: DefId(i as u64 + 1),
                    pitch: PitchSpec::Midi(pitch),
                    velocity: 0.8,
                    tie_from: None,
                }],
                gate: 1.0,
            })
            .collect(),
        syllables: Vec::new(),
    }
}

fn device(node: u32, path: &str, type_id: &str, zones: Vec<SampleZoneSpec>) -> DeviceInstanceSpec {
    DeviceInstanceSpec {
        node_id: NodeId(node),
        path: path.into(),
        spec: DeviceSpec {
            type_id: type_id.into(),
            category: DeviceCategory::Instrument,
            audio_in_channels: 0,
            audio_out_channels: 2,
            sidechain_in_channels: 0,
            params: Vec::new(),
            supports_exact_checkpoint: true,
        },
        param_values: Vec::new(),
        voice_mode: VoiceMode::Poly,
        patch: None,
        asset_path: None,
        plugin_bundle_id: None,
        extra: Some(Box::new(DeviceExtraSpec {
            zones,
            ..DeviceExtraSpec::default()
        })),
    }
}

fn track(id: &str, part: Option<&str>, node: Option<u32>) -> TrackBinding {
    TrackBinding {
        track_id: id.into(),
        part_id: part.map(str::to_owned),
        instrument_node: node.map(NodeId),
        insert_nodes: Vec::new(),
        output_bus: "master".into(),
        send_gain_db: 0.0,
        pan: 0.0,
        solo: false,
        extra_sends: Vec::new(),
    }
}

fn bus(id: &str, node: u32) -> BusBinding {
    BusBinding {
        bus_id: id.into(),
        node_id: NodeId(node),
        insert_nodes: Vec::new(),
        output_bus: None,
        gain_db: 0.0,
        pan: 0.0,
    }
}

/// A piece with one part `keys` played by track `keys_trk` on `instrument`.
struct Piece {
    topology: SessionTopology,
    parts: muz_score::CompiledParts,
    performed: BTreeMap<String, PerformedPart>,
}

impl Piece {
    fn new(notes: &[(f64, f64, f64)], instrument: DeviceInstanceSpec) -> Self {
        let keys = part("keys", notes);
        let topology = SessionTopology {
            spine: spine(),
            tracks: vec![track("keys_trk", Some("keys"), Some(1))],
            buses: vec![bus("master", 90), bus("mix_bus", 91)],
            devices: vec![instrument],
            ..SessionTopology::default()
        };
        let tones = lower_part(&keys, &topology.spine).unwrap();
        let voices = allocate_voices(&tones);
        Self {
            parts: BTreeMap::from([(
                "keys".to_owned(),
                muz_score::CompiledPart::from_score(keys, muz_types::VoiceMode::Poly).into(),
            )]),
            performed: BTreeMap::from([("keys".to_owned(), (tones, voices))]),
            topology,
        }
    }

    fn check(&mut self, target: &str, rules: Vec<GateRule>) -> Vec<GateMetric> {
        self.topology.gates = vec![GateDecl::new(target, rules)];
        self.run(&[], Path::new(""))
    }

    fn run(&self, assertions: &[CheckAssertionResult], root_dir: &Path) -> Vec<GateMetric> {
        evaluate_static_checks(&StaticCheckInput {
            topology: &self.topology,
            parts: &self.parts,
            performed: &views(&self.performed),
            assertions,
            root_dir,
        })
    }
}

fn synth() -> DeviceInstanceSpec {
    device(1, "keys_trk.instrument", "synth.studio", Vec::new())
}

fn write_wav(path: &Path, seconds: f64) {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 8000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(path, spec).unwrap();
    for i in 0..(seconds * 8000.0) as usize {
        writer
            .write_sample(((i as f32 * 0.05).sin() * 8000.0) as i16)
            .unwrap();
    }
    writer.finalize().unwrap();
}

fn zone(path: &str, lokey: u8, hikey: u8) -> SampleZoneSpec {
    SampleZoneSpec {
        path: path.into(),
        root_midi: 60.0,
        lokey,
        hikey,
        ..SampleZoneSpec::default()
    }
}

fn any_scope<F: Fn(GateBound, GateScope) -> GateRule>(make: F, bound: GateBound) -> GateRule {
    make(bound, GateScope::Any)
}

#[test]
fn bounds_admit_exactly_what_the_comparator_says() {
    let below = GateBound::Ceiling {
        max: 1.0,
        inclusive: false,
    };
    assert!(below.admits(0.999) && !below.admits(1.0));
    assert!(GateBound::at_most(1.0).admits(1.0) && !GateBound::at_most(1.0).admits(1.001));
    let above = GateBound::Floor {
        min: 1.0,
        inclusive: false,
    };
    assert!(above.admits(1.001) && !above.admits(1.0));
    assert!(GateBound::at_least(1.0).admits(1.0) && !GateBound::at_least(1.0).admits(0.999));
    let window = GateBound::window(-2.0, 3.0);
    assert!(window.admits(-2.0) && window.admits(3.0));
    assert!(!window.admits(-2.001) && !window.admits(3.001));
    for bound in [below, above, window] {
        assert!(!bound.admits(f64::NAN));
    }
    assert_eq!(window.nearest_limit(-5.0), -2.0);
    assert_eq!(window.nearest_limit(9.0), 3.0);
}

/// K1/K2: every numeric acoustic rule obeys floor, ceiling and window alike.
#[test]
fn every_acoustic_rule_honours_floor_ceiling_and_window() {
    let left = sine(100.0, 0.25, RATE as usize * 2);
    let right: Vec<f32> = sine(100.0, 0.2, RATE as usize * 2)
        .iter()
        .zip(sine(3000.0, 0.05, RATE as usize * 2))
        .map(|(a, b)| a + b)
        .collect();
    let audio = AudioMeasurements::new(&left, &right, RATE);
    let reference = (vec![0.0; left.len()], vec![0.0; right.len()]);
    type Make = fn(GateBound, GateScope) -> GateRule;
    let rules: [(&str, f64, Make); 8] = [
        ("lufs", audio.integrated_lufs, |bound, scope| {
            GateRule::Lufs { bound, scope }
        }),
        ("lra", audio.lra_lu, |bound, scope| GateRule::Lra {
            bound,
            scope,
        }),
        ("true_peak", audio.true_peak_dbtp, |bound, scope| {
            GateRule::TruePeak { bound, scope }
        }),
        ("crest", audio.crest_db, |bound, scope| {
            GateRule::CrestFactor { bound, scope }
        }),
        (
            "ltas.2000-4000",
            audio.ltas_band_db(2000.0, 4000.0),
            |bound, scope| GateRule::LtasBand {
                low_hz: 2000.0,
                high_hz: 4000.0,
                bound,
                scope,
            },
        ),
        ("ms_ratio", audio.mid_side_db, |bound, scope| {
            GateRule::MidSideRatio { bound, scope }
        }),
        (
            "sub_mono_corr",
            audio.sub_mono_correlation(150.0),
            |bound, scope| GateRule::SubMonoCorr {
                cutoff_hz: 150.0,
                bound,
                scope,
            },
        ),
        (
            "stem_null",
            stem_null_diff_db(&left, &right, &reference.0, &reference.1).unwrap(),
            |bound, scope| GateRule::StemNull { bound, scope },
        ),
    ];
    for (id, value, make) in rules {
        assert!(value.is_finite(), "{id} measured {value}");
        let cases = [
            (GateBound::at_most(value + 0.5), GateSeverity::Pass),
            (GateBound::at_most(value - 0.5), GateSeverity::Fail),
            (GateBound::at_least(value - 0.5), GateSeverity::Pass),
            (GateBound::at_least(value + 0.5), GateSeverity::Fail),
            (
                GateBound::window(value - 0.5, value + 0.5),
                GateSeverity::Pass,
            ),
            (
                GateBound::window(value + 0.5, value + 1.0),
                GateSeverity::Fail,
            ),
            (
                GateBound::window(value - 1.0, value - 0.5),
                GateSeverity::Fail,
            ),
        ];
        for (bound, expected) in cases {
            let decls = [GateDecl::new("master", vec![any_scope(make, bound)])];
            let metrics = evaluate_acoustic_gates(
                &decls,
                "master",
                None,
                &left,
                &right,
                RATE,
                Some((&reference.0, &reference.1)),
            );
            assert_eq!(metrics.len(), 1, "{id} {bound:?}");
            assert_eq!(metrics[0].gate_id, id);
            assert_eq!(metrics[0].severity, expected, "{id} {bound:?} at {value}");
            assert_eq!(metrics[0].threshold, Some(bound.nearest_limit(value)));
        }
    }
}

/// K7: a render with a non-finite sample fails every acoustic rule.
#[test]
fn non_finite_audio_fails_every_acoustic_rule() {
    let mut left = sine(440.0, 0.2, RATE as usize);
    let right = left.clone();
    left[100] = f32::INFINITY;
    let scope = GateScope::Any;
    // Bounds no measurement could miss.
    let wide = GateBound::window(-1.0e9, 1.0e9);
    let rules = vec![
        GateRule::Lufs {
            bound: wide,
            scope: scope.clone(),
        },
        GateRule::Lra {
            bound: wide,
            scope: scope.clone(),
        },
        GateRule::TruePeak {
            bound: wide,
            scope: scope.clone(),
        },
        GateRule::CrestFactor {
            bound: wide,
            scope: scope.clone(),
        },
        GateRule::LtasBand {
            low_hz: 100.0,
            high_hz: 1000.0,
            bound: wide,
            scope: scope.clone(),
        },
        GateRule::MidSideRatio {
            bound: wide,
            scope: scope.clone(),
        },
        GateRule::SubMonoCorr {
            cutoff_hz: 150.0,
            bound: wide,
            scope,
        },
    ];
    let count = rules.len();
    let decls = [GateDecl::new("master", rules)];
    let metrics = evaluate_acoustic_gates(&decls, "master", None, &left, &right, RATE, None);
    assert_eq!(metrics.len(), count);
    for m in &metrics {
        assert_eq!(m.severity, GateSeverity::Fail, "{}", m.gate_id);
        assert_eq!(reason(m), Some(GateUnevaluated::InvalidAudio));
    }
}

#[test]
fn silence_has_no_loudness_and_mono_has_a_finite_side_ratio() {
    let silent = vec![0.0_f32; RATE as usize];
    let decls = [GateDecl::new(
        "master",
        vec![
            GateRule::Lufs {
                bound: GateBound::at_most(-10.0),
                scope: GateScope::Any,
            },
            GateRule::TruePeak {
                bound: GateBound::at_most(-1.0),
                scope: GateScope::Any,
            },
        ],
    )];
    let metrics = evaluate_acoustic_gates(&decls, "master", None, &silent, &silent, RATE, None);
    // Silence has no integrated loudness to compare, so a ceiling cannot pass.
    let lufs = find(&metrics, "lufs", "master");
    assert_eq!(lufs.severity, GateSeverity::Fail);
    assert_eq!(reason(lufs), Some(GateUnevaluated::NotFinite));
    // Its peak is the measurement floor, which a ceiling admits.
    let peak = find(&metrics, "true_peak", "master");
    assert_eq!((peak.value, peak.severity), (DB_FLOOR, GateSeverity::Pass));

    let mono = sine(200.0, 0.3, RATE as usize);
    let decls = [GateDecl::new(
        "master",
        vec![GateRule::MidSideRatio {
            bound: GateBound::at_least(30.0),
            scope: GateScope::Any,
        }],
    )];
    let metrics = evaluate_acoustic_gates(&decls, "master", None, &mono, &mono, RATE, None);
    assert_eq!(metrics[0].severity, GateSeverity::Pass);
    assert_eq!(metrics[0].value, -DB_FLOOR);
}

/// K6: `stem_null` measures against a supplied reference and says so when none is given.
#[test]
fn stem_null_compares_with_the_reference_signal() {
    let wave = sine(330.0, 0.2, RATE as usize);
    let louder: Vec<f32> = wave.iter().map(|s| s * 1.5).collect();
    let mut piece = Piece::new(&[(0.0, 1.0, 60.0)], synth());
    piece.topology.gates = vec![
        GateDecl::new(
            "master",
            vec![GateRule::StemNull {
                bound: GateBound::at_most(-90.0),
                scope: GateScope::Any,
            }],
        ),
        GateDecl::new(
            "keys_trk",
            vec![GateRule::StemNull {
                bound: GateBound::at_most(-90.0),
                scope: GateScope::Any,
            }],
        ),
    ];
    let stems = BTreeMap::from([("keys_trk".to_owned(), (wave.clone(), wave.clone()))]);
    let run = |references: &BTreeMap<String, StereoSignal>| {
        evaluate_acoustic_checks(&AcousticCheckInput {
            topology: &piece.topology,
            start_frame: 0,
            section: None,
            sample_rate: RATE,
            master: (&wave, &wave),
            stems: &stems,
            references,
        })
    };

    let none = run(&BTreeMap::new());
    for target in ["master", "keys_trk"] {
        let m = find(&none, "stem_null", target);
        assert_eq!(m.severity, GateSeverity::Warn);
        assert_eq!(reason(m), Some(GateUnevaluated::NoReference));
    }

    let references = BTreeMap::from([
        ("master".to_owned(), (wave.clone(), wave.clone())),
        ("keys_trk".to_owned(), (louder.clone(), louder)),
    ]);
    let with = run(&references);
    let same = find(&with, "stem_null", "master");
    assert_eq!(same.severity, GateSeverity::Pass);
    assert!(same.value <= DB_FLOOR, "{}", same.value);
    let differs = find(&with, "stem_null", "keys_trk");
    assert_eq!(differs.severity, GateSeverity::Fail);
    assert!(differs.value > -30.0, "{}", differs.value);
}

/// K8: bus targets are measured, and a target with no signal fails loudly.
#[test]
fn acoustic_rules_run_on_buses_and_fail_on_targets_without_a_signal() {
    let loud = sine(440.0, 0.9, RATE as usize);
    let quiet = sine(440.0, 0.01, RATE as usize);
    let ceiling = || {
        vec![GateRule::TruePeak {
            bound: GateBound::at_most(-12.0),
            scope: GateScope::Any,
        }]
    };
    let mut piece = Piece::new(&[(0.0, 1.0, 60.0)], synth());
    piece
        .topology
        .tracks
        .push(track("pad_a", Some("pad"), None));
    piece
        .topology
        .tracks
        .push(track("pad_b", Some("pad"), None));
    piece.topology.buses.push(bus("dry_bus", 92));
    piece.topology.gates = vec![
        GateDecl::new("mix_bus", ceiling()),
        GateDecl::new("keys", ceiling()),
        GateDecl::new("dry_bus", ceiling()),
        GateDecl::new("pad", ceiling()),
        GateDecl::new("mastre", ceiling()),
    ];
    let capture = AcousticCapture::for_render(&piece.topology, None);
    assert_eq!(capture.tracks, ["keys_trk".into()].into());
    assert_eq!(capture.buses, ["mix_bus".into(), "dry_bus".into()].into());
    let stems = BTreeMap::from([
        ("mix_bus".to_owned(), (loud.clone(), loud.clone())),
        ("keys_trk".to_owned(), (quiet.clone(), quiet.clone())),
    ]);
    let metrics = evaluate_acoustic_checks(&AcousticCheckInput {
        topology: &piece.topology,
        start_frame: 0,
        section: None,
        sample_rate: RATE,
        master: (&quiet, &quiet),
        stems: &stems,
        references: &BTreeMap::new(),
    });
    assert_eq!(metrics.len(), 5, "one metric per declaration: {metrics:#?}");
    assert_eq!(
        find(&metrics, "true_peak", "mix_bus").severity,
        GateSeverity::Fail
    );
    // A part target is measured on the one track that plays it.
    assert_eq!(
        find(&metrics, "true_peak", "keys").severity,
        GateSeverity::Pass
    );
    for (target, why) in [
        ("dry_bus", GateUnevaluated::NotRendered),
        ("pad", GateUnevaluated::PartNotOnOneTrack),
        ("mastre", GateUnevaluated::NotRendered),
    ] {
        let m = find(&metrics, "target.unresolved", target);
        assert_eq!(m.severity, GateSeverity::Fail, "{target}");
        assert_eq!(reason(m), Some(why), "{target}");
    }

    // Without rendering, a misspelled target fails whatever rules it holds.
    let statics = piece.run(&[], Path::new(""));
    let unknown: Vec<_> = statics
        .iter()
        .filter(|m| m.gate_id == "target.unresolved")
        .collect();
    assert_eq!(unknown.len(), 1, "{statics:#?}");
    assert_eq!(unknown[0].target, "mastre");
    assert_eq!(unknown[0].severity, GateSeverity::Fail);
    assert_eq!(reason(unknown[0]), Some(GateUnevaluated::UnknownTarget));
}

#[test]
fn score_rules_on_a_bus_fail_as_unresolved() {
    let mut piece = Piece::new(&[(0.0, 1.0, 60.0)], synth());
    let metrics = piece.check(
        "master",
        vec![GateRule::PitchRange {
            bound: GateBound::window(48.0, 72.0),
        }],
    );
    assert_eq!(metrics.len(), 1);
    assert_eq!(metrics[0].gate_id, "target.unresolved");
    assert_eq!(metrics[0].severity, GateSeverity::Fail);
    assert_eq!(reason(&metrics[0]), Some(GateUnevaluated::NoBoundPart));
}

/// Friction: loudness rules scoped to the full piece or to section renders.
#[test]
fn scope_limits_a_rule_to_full_or_section_renders() {
    let wave = sine(440.0, 0.2, RATE as usize);
    let rule = |scope| GateRule::Lufs {
        bound: GateBound::window(-200.0, 0.0),
        scope,
    };
    let ran = |scope: GateScope, section: Option<&str>| {
        let decls = [GateDecl::new("master", vec![rule(scope)])];
        evaluate_acoustic_gates(&decls, "master", section, &wave, &wave, RATE, None).len()
    };
    let named = |name: &str| GateScope::NamedSection(name.to_owned());
    assert_eq!(ran(GateScope::Any, None), 1);
    assert_eq!(ran(GateScope::Any, Some("verse#1")), 1);
    assert_eq!(ran(GateScope::Full, None), 1);
    assert_eq!(ran(GateScope::Full, Some("verse#1")), 0);
    assert_eq!(ran(GateScope::Section, None), 0);
    assert_eq!(ran(GateScope::Section, Some("verse#1")), 1);
    assert_eq!(ran(named("verse"), Some("verse#1")), 1);
    assert_eq!(ran(named("verse"), Some("verse#2")), 1);
    assert_eq!(ran(named("verse#2"), Some("verse#1")), 0);
    assert_eq!(ran(named("verse#2"), Some("verse#2")), 1);
    assert_eq!(ran(named("verse"), Some("chorus#1")), 0);
    assert_eq!(ran(named("verse"), None), 0);
}

#[test]
fn range_honours_a_floor_alone_and_reports_an_empty_part() {
    let mut piece = Piece::new(&[(0.0, 1.0, 59.0), (1.0, 1.0, 84.0)], synth());
    let floor = GateRule::PitchRange {
        bound: GateBound::Floor {
            min: 60.0,
            inclusive: false,
        },
    };
    let metrics = piece.check("keys_trk", vec![floor.clone()]);
    let m = find(&metrics, "range", "keys_trk");
    assert_eq!(
        (m.value, m.threshold, m.severity),
        (59.0, Some(60.0), GateSeverity::Fail)
    );
    let Some(GateDetail::Notes(notes)) = &m.detail else {
        panic!("no note named: {m:?}");
    };
    assert_eq!(notes[0].pitch_midi, 59.0);

    let ceiling = GateRule::PitchRange {
        bound: GateBound::at_most(84.0),
    };
    assert_eq!(
        piece.check("keys", vec![ceiling])[0].severity,
        GateSeverity::Pass
    );

    let mut empty = Piece::new(&[], synth());
    let metrics = empty.check("keys", vec![floor]);
    assert_eq!(metrics.len(), 1);
    assert_eq!(metrics[0].severity, GateSeverity::Warn);
    assert_eq!(reason(&metrics[0]), Some(GateUnevaluated::NoNotes));
}

/// K6: `overrun` integrates playback against the zones of the target's sampler.
#[test]
fn overrun_measures_held_notes_against_their_zone_recordings() {
    let dir = tempfile::tempdir().unwrap();
    write_wav(&dir.path().join("tone.wav"), 1.0);
    let sampler = |zones| device(1, "keys_trk.instrument", "sampler.zones", zones);
    let run = |notes: &[(f64, f64, f64)], zones: Vec<SampleZoneSpec>| {
        let mut piece = Piece::new(notes, sampler(zones));
        piece.topology.gates = vec![GateDecl::new("keys_trk", vec![GateRule::SampleOverrun])];
        let metrics = piece.run(&[], dir.path());
        find(&metrics, "sample.overrun", "keys_trk").clone()
    };
    let whole = || vec![zone("tone.wav", 0, 127)];

    // At 60 bpm the recording lasts a beat at its root and half a beat an octave up.
    let fits = run(&[(0.0, 1.0, 60.0), (2.0, 0.5, 72.0)], whole());
    assert_eq!(
        (fits.value, fits.threshold, fits.severity),
        (0.0, Some(0.0), GateSeverity::Pass)
    );

    let held = run(
        &[(0.0, 1.0, 60.0), (2.0, 2.0, 60.0), (5.0, 1.0, 72.0)],
        whole(),
    );
    assert_eq!((held.value, held.severity), (2.0, GateSeverity::Fail));
    let Some(GateDetail::Notes(notes)) = &held.detail else {
        panic!("no notes named: {held:?}");
    };
    assert_eq!(
        notes.iter().map(|n| n.pitch_midi).collect::<Vec<_>>(),
        [60.0, 72.0]
    );
    assert_eq!(notes[0].tick, ScoreTick(CANONICAL_PPQ * 2));

    // An offset shortens what is left; a later end point cannot lengthen the file.
    let mut late = zone("tone.wav", 0, 127);
    late.offset_s = 0.5;
    late.end_s = Some(4.0);
    assert_eq!(
        run(&[(0.0, 1.0, 60.0)], vec![late]).severity,
        GateSeverity::Fail
    );

    // Looped and one-shot zones never run out.
    let mut looped = zone("tone.wav", 0, 127);
    looped.loop_bounds_s = Some((0.2, 0.8));
    assert_eq!(
        run(&[(0.0, 4.0, 60.0)], vec![looped]).severity,
        GateSeverity::Pass
    );
    let mut one_shot = zone("tone.wav", 0, 127);
    one_shot.one_shot = true;
    assert_eq!(
        run(&[(0.0, 4.0, 60.0)], vec![one_shot]).severity,
        GateSeverity::Pass
    );

    // A sample whose length cannot be read is reported, not assumed to fit.
    let missing = run(&[(0.0, 4.0, 60.0)], vec![zone("absent.wav", 0, 127)]);
    assert_eq!(missing.severity, GateSeverity::Warn);
    assert_eq!(reason(&missing), Some(GateUnevaluated::SampleUnreadable));

    // On an instrument without zones the rule cannot run, and says so.
    let mut piece = Piece::new(&[(0.0, 4.0, 60.0)], synth());
    let metrics = piece.check("keys", vec![GateRule::SampleOverrun]);
    assert_eq!(metrics[0].severity, GateSeverity::Warn);
    assert_eq!(reason(&metrics[0]), Some(GateUnevaluated::NotZoneSampler));
}

#[test]
fn overrun_follows_a_glide_through_the_same_recording() {
    let dir = tempfile::tempdir().unwrap();
    write_wav(&dir.path().join("tone.wav"), 1.0);
    let mut piece = Piece::new(
        &[(0.0, 0.75, 60.0), (0.75, 0.75, 60.0)],
        device(
            1,
            "keys_trk.instrument",
            "sampler.zones",
            vec![zone("tone.wav", 0, 127)],
        ),
    );
    piece.topology.gates = vec![GateDecl::new("keys", vec![GateRule::SampleOverrun])];
    // Two separate attacks each fit inside the one-second recording.
    let apart = piece.run(&[], dir.path());
    assert_eq!(
        find(&apart, "sample.overrun", "keys").severity,
        GateSeverity::Pass
    );

    // Tied, the second note continues the first voice and runs past the end.
    let performed = piece.performed.get_mut("keys").unwrap();
    performed.0[1].tie_from = Some(TieFrom {
        prev_tone: performed.0[0].tone_id,
        glide: Seconds(0.0),
    });
    performed.1 = allocate_voices(&performed.0);
    assert_eq!(performed.1, [(0, false), (0, true)]);
    let tied = piece.run(&[], dir.path());
    let m = find(&tied, "sample.overrun", "keys");
    assert_eq!((m.value, m.severity), (1.0, GateSeverity::Fail));
}

/// Friction: notes that no zone of a zone sampler answers are dropped by the engine.
#[test]
fn notes_outside_every_sampler_zone_are_reported() {
    let zones = || vec![zone("a.wav", 36, 47), zone("b.wav", 60, 71)];
    let sampler = || device(1, "keys_trk.instrument", "sampler.zones", zones());
    let notes = [
        (0.0, 1.0, 40.0),
        (1.0, 1.0, 50.0),
        (2.0, 1.0, 65.0),
        (3.0, 1.0, 72.0),
    ];

    // Undeclared: a warning names the track and the uncovered pitches.
    let piece = Piece::new(&notes, sampler());
    let metrics = piece.run(&[], Path::new(""));
    assert_eq!(metrics.len(), 1, "{metrics:#?}");
    let warn = find(&metrics, "zone_coverage", "keys_trk");
    assert_eq!(
        (warn.value, warn.threshold, warn.severity),
        (2.0, Some(0.0), GateSeverity::Warn)
    );
    let Some(GateDetail::Notes(named)) = &warn.detail else {
        panic!("no notes named: {warn:?}");
    };
    assert_eq!(
        named.iter().map(|n| n.pitch_midi).collect::<Vec<_>>(),
        [50.0, 72.0]
    );

    // Declared: the same finding fails, once.
    let mut piece = Piece::new(&notes, sampler());
    let metrics = piece.check("keys", vec![GateRule::ZoneCoverage]);
    assert_eq!(metrics.len(), 1, "{metrics:#?}");
    assert_eq!(
        (metrics[0].value, metrics[0].severity),
        (2.0, GateSeverity::Fail)
    );

    // Covered notes pass, and nothing is reported when nothing is declared.
    let mut covered = Piece::new(&notes[..1], sampler());
    assert!(covered.run(&[], Path::new("")).is_empty());
    let metrics = covered.check("keys_trk", vec![GateRule::ZoneCoverage]);
    assert_eq!(
        (metrics[0].value, metrics[0].severity),
        (0.0, GateSeverity::Pass)
    );

    // A velocity layer that no note reaches leaves the note uncovered.
    let mut soft_only = zone("a.wav", 0, 127);
    soft_only.hivel = 40;
    let layered = Piece::new(
        &notes[..1],
        device(1, "keys_trk.instrument", "sampler.zones", vec![soft_only]),
    );
    assert_eq!(layered.run(&[], Path::new(""))[0].value, 1.0);

    // Another instrument has no zones to check.
    let mut other = Piece::new(&notes, synth());
    assert!(other.run(&[], Path::new("")).is_empty());
    let metrics = other.check("keys", vec![GateRule::ZoneCoverage]);
    assert_eq!(metrics[0].severity, GateSeverity::Warn);
    assert_eq!(reason(&metrics[0]), Some(GateUnevaluated::NotZoneSampler));
}

#[test]
fn sfz_coverage_checks_performed_attacks_against_the_resolved_program() {
    let dir = tempfile::tempdir().unwrap();
    let mut instrument = device(1, "keys_trk.instrument", "sampler.sfz", vec![]);
    instrument.asset_path = Some("bank.sfz".into());
    instrument.extra.as_mut().unwrap().sfz_options = Some(muz_types::SfzProgramOptions {
        defines: BTreeMap::from([("LAST".into(), "62".into())]),
        ..Default::default()
    });
    std::fs::write(
        dir.path().join("bank.sfz"),
        "<group> sw_last=24 hivel=101\n#include \"layers.sfz\"\n",
    )
    .unwrap();
    // No sample files are installed. The controller-only region cannot fill holes.
    let layers = dir.path().join("layers.sfz");
    std::fs::write(
        &layers,
        "<region> sample=a.wav key=60\n\
         <region> sample=b.wav key=$LAST lovel=102 hivel=127\n\
         <region> sample=c.wav on_locc64=64 on_hicc64=127\n",
    )
    .unwrap();
    let mut piece = Piece::new(
        &[
            (0., 1., 24.),
            (1., 1., 60.),
            (2., 1., 60.),
            (3., 1., 61.),
            (4., 1., 62.),
            (5., 1., 63.),
        ],
        instrument,
    );
    let (tones, _) = piece.performed.get_mut("keys").unwrap();
    tones[1].velocity = 101. / 127.;
    // The default velocity 0.8 rounds to 102.
    piece.topology.gates = vec![GateDecl::new("keys", vec![GateRule::ZoneCoverage])];
    let metrics = piece.run(&[], dir.path());
    assert_eq!(metrics.len(), 1);
    let m = find(&metrics, "zone_coverage", "keys");
    assert_eq!((m.severity, m.value), (GateSeverity::Fail, 3.0));
    let Some(GateDetail::Notes(notes)) = &m.detail else {
        panic!("{m:?}");
    };
    assert_eq!(
        notes.iter().map(|n| n.pitch_midi).collect::<Vec<_>>(),
        [60., 61., 63.]
    );
    assert_eq!(notes[0].tick, ScoreTick(2 * CANONICAL_PPQ));

    let (tones, voices) = piece.performed.get_mut("keys").unwrap();
    tones[2].velocity = 0.5;
    tones[3].tie_from = Some(TieFrom {
        prev_tone: tones[2].tone_id,
        glide: Seconds(0.1),
    });
    tones[5].pitch_midi = 62.;
    *voices = allocate_voices(tones);
    piece.topology.gates = vec![GateDecl::new(
        "keys_trk",
        vec![GateRule::ZoneCoverage, GateRule::SampleOverrun],
    )];
    let metrics = piece.run(&[], dir.path());
    assert_eq!(metrics[0].severity, GateSeverity::Pass, "{metrics:?}");
    assert_eq!(reason(&metrics[1]), Some(GateUnevaluated::NotZoneSampler));

    std::fs::remove_file(&layers).unwrap();
    let metrics = piece.run(&[], dir.path());
    assert_eq!(metrics[0].severity, GateSeverity::Warn);
    assert_eq!(reason(&metrics[0]), Some(GateUnevaluated::SfzUnreadable));
    for invalid in [
        "",
        "<region> sample=a.wav key=invalid",
        "<region> sample=a.wav hivel=invalid",
        "<region> sample=a.wav lokey=72 hikey=60",
    ] {
        std::fs::write(&layers, invalid).unwrap();
        let metrics = piece.run(&[], dir.path());
        assert_eq!(reason(&metrics[0]), Some(GateUnevaluated::SfzUnreadable));
    }
}

/// K9: a false assertion is a failing metric with its location and operands.
#[test]
fn assertions_become_metrics_with_location_and_operands() {
    let piece = Piece::new(&[(0.0, 1.0, 60.0)], synth());
    let span = ByteSpan { start: 40, end: 58 };
    let failed = CheckAssertionResult {
        passed: false,
        message: Some("a must exceed b".into()),
        file: "/project/song.mz".into(),
        span,
        line: 20,
        comparison: Some(GateComparison {
            op: GateCompareOp::Gt,
            lhs: "4".into(),
            rhs: "5".into(),
        }),
        operands: Some((4.0, 5.0)),
    };
    let opaque = CheckAssertionResult {
        passed: false,
        message: None,
        file: "/project/song.mz".into(),
        span,
        line: 21,
        comparison: None,
        operands: None,
    };
    let passed = CheckAssertionResult {
        passed: true,
        line: 22,
        ..opaque.clone()
    };
    let metrics = piece.run(&[failed, opaque, passed], Path::new(""));
    assert_eq!(metrics.len(), 3);
    assert!(metrics.iter().all(|m| m.gate_id == "assert"));

    let m = &metrics[0];
    assert_eq!(m.target, "song.mz:20");
    assert_eq!(
        (m.value, m.threshold, m.severity),
        (4.0, Some(5.0), GateSeverity::Fail)
    );
    assert_eq!(
        m.location,
        Some(SourceLocation {
            file: "/project/song.mz".into(),
            span,
        })
    );
    let Some(GateDetail::Assertion {
        message,
        comparison,
    }) = &m.detail
    else {
        panic!("no assertion detail: {m:?}");
    };
    assert_eq!(message.as_deref(), Some("a must exceed b"));
    let comparison = comparison.as_ref().unwrap();
    assert_eq!(
        (
            comparison.op,
            comparison.lhs.as_str(),
            comparison.rhs.as_str()
        ),
        (GateCompareOp::Gt, "4", "5")
    );

    assert_eq!(
        (metrics[1].value, metrics[1].threshold, metrics[1].severity),
        (0.0, None, GateSeverity::Fail)
    );
    assert_eq!(
        (metrics[2].value, metrics[2].severity),
        (1.0, GateSeverity::Pass)
    );
}

#[test]
fn metrics_carry_the_location_of_their_rule() {
    let mut piece = Piece::new(&[(0.0, 1.0, 60.0)], synth());
    let at = |start| SourceLocation {
        file: "song.mz".into(),
        span: ByteSpan {
            start,
            end: start + 5,
        },
    };
    piece.topology.gates = vec![GateDecl {
        target: "keys".into(),
        rules: vec![
            GateRule::Monophonic {
                max_overlap_ticks: 0,
            },
            GateRule::TruePeak {
                bound: GateBound::at_most(0.0),
                scope: GateScope::Any,
            },
        ],
        location: Some(at(0)),
        rule_locations: vec![at(10), at(30)],
    }];
    let statics = piece.run(&[], Path::new(""));
    assert_eq!(find(&statics, "monophonic", "keys").location, Some(at(10)));

    let wave = sine(440.0, 0.1, RATE as usize);
    let stems = BTreeMap::from([("keys_trk".to_owned(), (wave.clone(), wave.clone()))]);
    let acoustic = evaluate_acoustic_checks(&AcousticCheckInput {
        topology: &piece.topology,
        start_frame: 0,
        section: None,
        sample_rate: RATE,
        master: (&wave, &wave),
        stems: &stems,
        references: &BTreeMap::new(),
    });
    assert_eq!(find(&acoustic, "true_peak", "keys").location, Some(at(30)));

    // A metric without location or detail keeps the JSON shape it always had.
    let json =
        serde_json::to_value(metric("lra", "master", None, 1.0, None, GateSeverity::Pass)).unwrap();
    let mut keys: Vec<&str> = json
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "baseline_delta",
            "gate_id",
            "section",
            "severity",
            "target",
            "threshold",
            "value"
        ]
    );
}

#[test]
fn sample_lengths_are_read_from_wav_and_flac_headers() {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("tone.wav");
    write_wav(&wav, 1.25);
    assert_eq!(sample_seconds(&wav), Some(1.25));

    // `fLaC`, a STREAMINFO block header, then 44.1 kHz and 88200 samples in the
    // packed rate / channels / depth / total-samples field.
    let mut flac = b"fLaC".to_vec();
    flac.extend([0x00, 0x00, 0x00, 0x22]);
    flac.extend([0x10, 0x00, 0x10, 0x00, 0, 0, 0, 0, 0, 0]);
    flac.extend([0x0a, 0xc4, 0x42, 0xf0, 0x00, 0x01, 0x58, 0x88]);
    flac.extend([0_u8; 16]);
    let path = dir.path().join("tone.flac");
    std::fs::write(&path, flac).unwrap();
    assert_eq!(sample_seconds(&path), Some(2.0));

    assert_eq!(sample_seconds(&dir.path().join("absent.wav")), None);
    std::fs::write(dir.path().join("tone.ogg"), b"OggS").unwrap();
    assert_eq!(sample_seconds(&dir.path().join("tone.ogg")), None);
}

#[test]
fn a_restarted_analysis_keeps_planar_residuals_reference_hashes_and_master_rows() {
    let mut piece = Piece::new(&[(0., 1., 60.)], synth());
    let null = GateRule::StemNull {
        bound: GateBound::at_most(-90.),
        scope: GateScope::Any,
    };
    piece.topology.gates = vec![
        GateDecl::new("keys", vec![null.clone(), null.clone()]),
        GateDecl::new(
            "master",
            vec![
                null.clone(),
                GateRule::SubMonoCorr {
                    cutoff_hz: 231.,
                    bound: GateBound::at_least(-1.),
                    scope: GateScope::Any,
                },
            ],
        ),
        GateDecl::new("keys_trk", vec![null.clone()]),
        GateDecl::new("typo", vec![null]),
    ];
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("before.wav");
    let n = 48001;
    let l = sine(330., 0.3, n);
    let r = sine(637., 0.4, n);
    let a = sine(330., 0.2999, n);
    let b = sine(637., 0.39, n);
    muz_kernels::write_wav_stereo(&wav, RATE, &a, &b).unwrap();
    let paths = BTreeMap::from([("keys".into(), wav.clone()), ("master".into(), wav)]);
    let references = BTreeMap::from([
        ("keys".into(), (a.clone(), b.clone())),
        ("master".into(), (a, b)),
    ]);
    for end in [n, n - 1] {
        let stems = BTreeMap::from([("keys_trk".into(), (l[..end].to_vec(), r[..end].to_vec()))]);
        let expected = evaluate_acoustic_report(&AcousticCheckInput {
            topology: &piece.topology,
            section: None,
            sample_rate: RATE,
            start_frame: 121,
            master: (&l[..end], &r[..end]),
            stems: &stems,
            references: &references,
        });
        let mut checks = StreamingChecks::new(&piece.topology, None, RATE, true, &paths).unwrap();
        checks.append("master", &r[..11111], &l[..11111]).unwrap();
        checks.append("keys_trk", &r, &l).unwrap();
        checks.restart().unwrap();
        for (l, r) in l[..end].chunks(1373).zip(r[..end].chunks(1373)) {
            checks.append("keys_trk", l, r).unwrap();
            checks.append("master", l, r).unwrap();
        }
        let actual = checks.finish(121).unwrap();
        assert_eq!(format!("{actual:?}"), format!("{expected:?}"));
    }
}
