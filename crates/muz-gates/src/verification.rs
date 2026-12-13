use super::*;
use muz_perform::lower_part;
use muz_score::{PitchSpec, ScoreEvent, SyllableSpan, ToneAtom};
use muz_types::{
    CANONICAL_PPQ, DefId, GateScope, Meter, ScoreTick, SectionSpine, TempoCurve, TickSpan, TieFrom,
};
use std::f64::consts::{FRAC_PI_4, TAU};

fn find<'a>(metrics: &'a [GateMetric], id: &str) -> &'a GateMetric {
    metrics.iter().find(|metric| metric.gate_id == id).unwrap()
}

fn vocal_fixture(bars: i64, word: &str) -> (PartScore, FormSpine) {
    let meter = Meter { beats: 4, unit: 4 };
    let bar = meter.bar_ticks().0;
    let eighth = CANONICAL_PPQ / 2;
    let spine = FormSpine {
        sections: vec![SectionSpine {
            id: "verse".into(),
            span: TickSpan {
                start: ScoreTick(0),
                end: ScoreTick(bar * bars),
            },
            meter,
            tempo: TempoCurve::ConstantBpm(120.0),
            harmony: Vec::new(),
            meter_changes: Vec::new(),
        }],
        ..FormSpine::default()
    };
    let mut part = PartScore {
        part_id: "vocal".into(),
        ..PartScore::default()
    };
    let syllables = word_syllables(word);
    for i in 0..bars {
        for (j, (onset, nucleus, coda, _)) in syllables.iter().enumerate() {
            let id = DefId(part.events.len() as u64);
            let tick = i * bar + j as i64 * eighth;
            part.events.push(ScoreEvent::Voicing {
                voicing_id: id,
                at: ScoreTick(tick),
                dur: ScoreTick(eighth),
                tones: vec![ToneAtom {
                    id,
                    pitch: PitchSpec::Midi(65.0),
                    velocity: 1.0,
                    tie_from: None,
                }],
                gate: 1.0,
            });
            part.syllables.push(SyllableSpan {
                span: TickSpan {
                    start: ScoreTick(tick),
                    end: ScoreTick(tick + eighth),
                },
                text: String::new(),
                text_at: None,
                onset_consonants: onset.clone(),
                nucleus_vowel: nucleus.clone(),
                coda_consonants: coda.clone(),
                following: Vec::new(),
            });
        }
    }
    (part, spine)
}

#[test]
fn cmudict_and_spelling_fallback_preserve_stress_and_phone_order() {
    assert_eq!(
        lookup_word_phones("“MuSiC!”"),
        ["M", "Y", "UW1", "Z", "IH0", "K"]
    );
    assert_eq!(lookup_word_phones("you’ve"), lookup_word_phones("you've"));
    assert_eq!(
        word_syllables("airborne")
            .iter()
            .map(|s| s.3)
            .collect::<Vec<_>>(),
        [1, 2]
    );
    assert_eq!(
        word_syllables("about"),
        vec![
            (vec![], "AH0".to_owned(), vec![], 0),
            (vec!["B".into()], "AW1".into(), vec!["T".into()], 1),
        ]
    );

    let word = "splavification";
    let phones = lookup_word_phones(word);
    let syllables = word_syllables(word);
    assert!(syllables.len() >= 4);
    assert_eq!(syllables[syllables.len() - 2].3, 1);
    let joined: Vec<_> = syllables
        .into_iter()
        .flat_map(|(onset, vowel, coda, _)| onset.into_iter().chain([vowel]).chain(coda))
        .collect();
    assert_eq!(phones, joined);
    assert_eq!(lookup_word_phones("…"), ["AH1"]);
}

#[test]
fn prosody_checks_a_64_bar_vocal() {
    let (clean, spine) = vocal_fixture(64, "music");
    let clean_tones = lower_part(&clean, &spine).unwrap();
    let (inverted, _) = vocal_fixture(64, "about");
    let inverted_tones = lower_part(&inverted, &spine).unwrap();

    let clean_metrics = check_part_prosody(&clean, &clean_tones, &spine, 3.0);
    assert!(
        clean_metrics
            .iter()
            .all(|m| m.severity == GateSeverity::Pass)
    );

    let metrics = check_part_prosody(&inverted, &inverted_tones, &spine, 0.4);
    let breath = find(&metrics, "prosody.max_phrase");
    assert_eq!((breath.severity, breath.value), (GateSeverity::Fail, 0.5));
    let stress = find(&metrics, "prosody.stress_meter");
    assert_eq!((stress.severity, stress.value), (GateSeverity::Warn, 64.0));
}

#[test]
fn prosody_uses_performed_breaths_and_checks_melisma_articulation() {
    let (mut part, spine) = vocal_fixture(1, "music");
    let end = part.syllables[1].span.end;
    let first = &mut part.syllables[0];
    first.span.end = end;
    first.coda_consonants = vec!["S".into(), "T".into(), "S".into()];
    part.syllables.truncate(1);

    let mut tones = lower_part(&part, &spine).unwrap();
    tones[0].release = Seconds(0.1);
    tones[1].release = Seconds(0.33);
    tones.reverse();
    let metrics = check_part_prosody(&part, &tones, &spine, 0.15);
    let breath = find(&metrics, "prosody.max_phrase");
    assert_eq!((breath.value, breath.severity), (0.1, GateSeverity::Pass));
    assert_eq!(
        find(&metrics, "prosody.consonant_cluster").severity,
        GateSeverity::Warn
    );
    assert_eq!(
        find(&metrics, "prosody.syllable_coda").severity,
        GateSeverity::Pass
    );

    let coda = tones[0].phones.split_off(1);
    tones[1].phones.extend(coda);
    let metrics = check_part_prosody(&part, &tones, &spine, 0.15);
    assert_eq!(
        find(&metrics, "prosody.syllable_coda").severity,
        GateSeverity::Fail
    );
}

#[test]
fn static_declarations_use_the_target_performance_and_return_typed_results() {
    let (part, spine) = vocal_fixture(1, "music");
    let target = part.part_id.clone();
    let tones = lower_part(&part, &spine).unwrap();
    let parts = BTreeMap::from([(target.clone(), compiled(part))]);
    let performed = BTreeMap::from([(target.clone(), (tones, vec![]))]);
    let decls = [GateDecl::new(
        target,
        vec![
            GateRule::Prosody { max_phrase_s: 1.0 },
            GateRule::PitchRange {
                bound: GateBound::window(66.0, 72.0),
            },
            GateRule::SampleOverrun,
            GateRule::TruePeak {
                bound: GateBound::at_most(-1.0),
                scope: GateScope::Any,
            },
        ],
    )];
    let metrics = evaluate_static_gates(&decls, &parts, &performed, &spine);
    assert_eq!(metrics.len(), 6);
    let range = find(&metrics, "range");
    assert_eq!(
        (range.value, range.threshold, range.severity),
        (65.0, Some(66.0), GateSeverity::Fail)
    );
    // This entry point has no devices, so the rule reports that it cannot run.
    let overrun = find(&metrics, "sample.overrun");
    assert_eq!(overrun.severity, GateSeverity::Warn);
    assert_eq!(
        overrun.detail,
        Some(GateDetail::Unevaluated(GateUnevaluated::NotZoneSampler))
    );
}

#[test]
fn sample_glide_integrates_exponential_rate_in_both_directions() {
    let (part, spine) = vocal_fixture(1, "music");
    let mut tones = lower_part(&part, &spine).unwrap();
    tones[1].tie_from = Some(TieFrom {
        prev_tone: tones[0].tone_id,
        glide: Seconds(0.25),
    });
    for (first, second, first_rate) in [(60.0, 72.0, 1.0), (72.0, 60.0, 2.0)] {
        tones[0].pitch_midi = first;
        tones[1].pitch_midi = second;
        let metrics = check_voice_sample_overruns(
            &part.part_id,
            &tones,
            &[(0, false), (0, true)],
            60.0,
            Seconds(0.5),
        );
        let expected = 0.25 * (first_rate + std::f64::consts::LN_2.recip());
        assert_eq!(metrics.len(), 1);
        assert!((metrics[0].value - expected).abs() < 1e-12);
    }
}

const RATE: u32 = 48_000;

fn sine(hz: f64, amplitude: f64, frames: usize) -> Vec<f32> {
    (0..frames)
        .map(|i| (amplitude * (TAU * hz * i as f64 / f64::from(RATE)).sin()) as f32)
        .collect()
}

#[test]
fn stereo_sine_has_expected_lufs_lra_crest_and_mid_side() {
    let wave = sine(1000.0, 10.0_f64.powf(-18.0 / 20.0), RATE as usize * 4);
    let audio = AudioMeasurements::new(&wave, &wave, RATE);
    assert!(
        (audio.integrated_lufs + 18.0).abs() < 0.1,
        "{}",
        audio.integrated_lufs
    );
    assert!(audio.lra_lu.abs() < 0.1);
    assert!((audio.crest_db - 3.0103).abs() < 0.001);
    // No side energy: the ratio is held at the measurement ceiling.
    assert_eq!(audio.mid_side_db, -DB_FLOOR);
}

#[test]
fn oversampling_catches_a_full_scale_inter_sample_peak() {
    // Use a quarter-sample-rate sine so the phase-shifted native samples are all ±1.
    let wave: Vec<_> = (0..2048)
        .map(|i| {
            // A smooth edge taper keeps transient peaks below the interior peak.
            let edge = i.min(2047 - i).min(256) as f64 / 256.0;
            let window = 0.5 - 0.5 * (std::f64::consts::PI * edge).cos();
            (std::f64::consts::SQRT_2 * (TAU * i as f64 / 4.0 + FRAC_PI_4).sin() * window) as f32
        })
        .collect();
    assert!(wave.iter().all(|sample| sample.abs() <= 1.0));
    let audio = AudioMeasurements::new(&wave, &wave, RATE);
    assert!(
        (audio.true_peak_dbtp - 3.0103).abs() < 0.01,
        "{}",
        audio.true_peak_dbtp
    );
}

#[test]
fn welch_ltas_discriminates_bands_including_anti_phase_audio() {
    let low = sine(1000.0, 0.2, RATE as usize);
    let high = sine(6000.0, 0.2, RATE as usize);
    let inverse: Vec<_> = high.iter().map(|&s| -s).collect();
    let low = AudioMeasurements::new(&low, &low, RATE);
    let high = AudioMeasurements::new(&high, &inverse, RATE);
    assert!(low.ltas_band_db(4000.0, 8000.0) < -60.0);
    assert!(high.ltas_band_db(4000.0, 8000.0) > -0.01);
    assert!(high.ltas_band_db(2000.0, 4000.0) < -60.0);
    assert!(high.ltas_band_db(8000.0, 16000.0) < -60.0);
    assert!(low.ltas_third_octave_db(1000.0) > -0.01);
    assert_eq!(high.ltas_band_db(0.0, 24000.0), 0.0);
}

#[test]
fn sub_correlation_filters_treble_and_stem_null_measures_rms_residual() {
    let bass = sine(60.0, 0.25, 8192);
    let treble = sine(6000.0, 0.75, bass.len());
    let left: Vec<_> = bass.iter().zip(&treble).map(|(a, b)| a + b).collect();
    let right: Vec<_> = bass.iter().zip(&treble).map(|(a, b)| b - a).collect();
    let audio = AudioMeasurements::new(&left, &right, RATE);
    assert!(audio.sub_mono_correlation(150.0) < -0.98);
    assert!(audio.sub_mono_correlation(24000.0) > 0.75);
    assert!(stem_null_diff_db(&left, &right, &left, &right).unwrap() <= -240.0);
    assert!((stem_null_diff_db(&[0.0], &[0.0], &[0.1], &[0.1]).unwrap() + 20.0).abs() < 1e-6);
}

#[test]
fn acoustic_declarations_match_target_and_apply_each_threshold() {
    let wave = sine(1000.0, 0.1, RATE as usize / 2);
    let right = vec![0.0; wave.len()];
    let scope = GateScope::Any;
    let decls = [
        GateDecl::new("other", vec![GateRule::SampleOverrun]),
        GateDecl::new(
            "mix",
            vec![
                GateRule::Lufs {
                    bound: GateBound::window(-24.0, -22.0),
                    scope: scope.clone(),
                },
                GateRule::Lra {
                    bound: GateBound::at_most(0.5),
                    scope: scope.clone(),
                },
                GateRule::TruePeak {
                    bound: GateBound::at_most(-21.0),
                    scope: scope.clone(),
                },
                GateRule::CrestFactor {
                    bound: GateBound::at_least(5.0),
                    scope: scope.clone(),
                },
                GateRule::LtasBand {
                    low_hz: 800.0,
                    high_hz: 1250.0,
                    bound: GateBound::window(-1.0, 0.0),
                    scope: scope.clone(),
                },
                GateRule::LtasBand {
                    low_hz: 4000.0,
                    high_hz: 8000.0,
                    bound: GateBound::window(-6.0, 0.0),
                    scope: scope.clone(),
                },
                GateRule::MidSideRatio {
                    bound: GateBound::window(-1.0, 1.0),
                    scope: scope.clone(),
                },
                GateRule::SubMonoCorr {
                    cutoff_hz: 150.0,
                    bound: GateBound::at_least(0.9),
                    scope: scope.clone(),
                },
                GateRule::StemNull {
                    bound: GateBound::at_most(-120.0),
                    scope,
                },
            ],
        ),
    ];
    let metrics = evaluate_acoustic_gates(
        &decls,
        "mix",
        Some("verse"),
        &wave,
        &right,
        RATE,
        Some((&wave, &right)),
    );
    assert_eq!(metrics.len(), 9);
    assert!(
        metrics
            .iter()
            .all(|m| m.target == "mix" && m.section.as_deref() == Some("verse"))
    );
    for id in [
        "lufs",
        "lra",
        "crest",
        "ltas.800-1250",
        "ms_ratio",
        "stem_null",
    ] {
        assert_eq!(find(&metrics, id).severity, GateSeverity::Pass, "{id}");
    }
    for id in ["true_peak", "ltas.4000-8000", "sub_mono_corr"] {
        assert_eq!(find(&metrics, id).severity, GateSeverity::Fail, "{id}");
    }
}

#[test]
fn baseline_deltas_match_gate_target_and_section_exactly() {
    let make =
        |id, target, section, value| metric(id, target, section, value, None, GateSeverity::Pass);
    let baseline = [
        make("crest", "mix", Some("verse"), 3.25),
        make("crest", "mix", None, 4.0),
        make("crest", "other", Some("verse"), 9.0),
        make("lra", "mix", Some("verse"), 1.0),
    ];
    let mut current = [
        make("crest", "mix", None, 3.5),
        make("crest", "mix", Some("verse"), 5.75),
        make("crest", "mix", Some("chorus"), 4.25),
        make("lra", "mix", Some("verse"), 1.75),
    ];
    current[2].baseline_delta = Some(99.0);
    attach_baseline_deltas("piece", &mut current, "piece", &baseline).unwrap();
    assert_eq!(
        current.map(|m| m.baseline_delta),
        [Some(-0.5), Some(2.5), None, Some(0.75)]
    );
}

#[test]
fn monophonic_static_check_passes_within_tolerance_and_fails_on_overlap_or_chord() {
    let spine = FormSpine {
        sections: vec![SectionSpine {
            id: "s1".into(),
            span: TickSpan {
                start: ScoreTick(0),
                end: ScoreTick(CANONICAL_PPQ * 4),
            },
            meter: Meter { beats: 4, unit: 4 },
            tempo: TempoCurve::ConstantBpm(120.0),
            harmony: Vec::new(),
            meter_changes: Vec::new(),
        }],
        ..FormSpine::default()
    };

    // Slight overlap of 20,000 ticks (< 1/32 beat = 30,000 ticks) -> Pass
    let ok_part = PartScore {
        part_id: "bass".into(),
        events: vec![
            ScoreEvent::Voicing {
                voicing_id: DefId(1),
                at: ScoreTick(0),
                dur: ScoreTick(CANONICAL_PPQ + 20_000),
                tones: vec![ToneAtom {
                    id: DefId(1),
                    pitch: PitchSpec::Midi(40.0),
                    velocity: 0.8,
                    tie_from: None,
                }],
                gate: 1.0,
            },
            ScoreEvent::Voicing {
                voicing_id: DefId(2),
                at: ScoreTick(CANONICAL_PPQ),
                dur: ScoreTick(CANONICAL_PPQ),
                tones: vec![ToneAtom {
                    id: DefId(2),
                    pitch: PitchSpec::Midi(43.0),
                    velocity: 0.8,
                    tie_from: None,
                }],
                gate: 1.0,
            },
        ],
        syllables: Vec::new(),
    };
    let ok_tones = lower_part(&ok_part, &spine).unwrap();
    let decls = [GateDecl::new(
        "bass",
        vec![GateRule::Monophonic {
            max_overlap_ticks: 30_000,
        }],
    )];
    let metrics = evaluate_static_gates(
        &decls,
        &BTreeMap::from([("bass".into(), compiled(ok_part.clone()))]),
        &BTreeMap::from([("bass".into(), (ok_tones, vec![]))]),
        &spine,
    );
    // Overlaps and their tolerance are performed seconds: a beat is 0.5 s at 120 bpm.
    let seconds = |ticks: i64| ticks as f64 / CANONICAL_PPQ as f64 * 0.5;
    let m = find(&metrics, "monophonic");
    assert_eq!(m.severity, GateSeverity::Pass);
    assert!((m.value - seconds(20_000)).abs() < 1e-9, "{m:?}");
    assert!(
        (m.threshold.unwrap() - seconds(30_000)).abs() < 1e-9,
        "{m:?}"
    );

    // Excessive overlap (240,000 ticks > 30,000) -> Fail
    let mut bad_part = ok_part;
    bad_part.events.push(ScoreEvent::Voicing {
        voicing_id: DefId(3),
        at: ScoreTick(CANONICAL_PPQ + CANONICAL_PPQ / 2),
        dur: ScoreTick(CANONICAL_PPQ),
        tones: vec![ToneAtom {
            id: DefId(3),
            pitch: PitchSpec::Midi(45.0),
            velocity: 0.8,
            tie_from: None,
        }],
        gate: 1.0,
    });
    let bad_tones = lower_part(&bad_part, &spine).unwrap();
    let bad_metrics = evaluate_static_gates(
        &decls,
        &BTreeMap::from([("bass".into(), compiled(bad_part))]),
        &BTreeMap::from([("bass".into(), (bad_tones, vec![]))]),
        &spine,
    );
    let bm = find(&bad_metrics, "monophonic");
    assert_eq!(bm.severity, GateSeverity::Fail);
    assert!(
        (bm.value - seconds(CANONICAL_PPQ / 2)).abs() < 1e-9,
        "{bm:?}"
    );
}

#[test]
fn static_gates_resolve_track_targets_run_stress_meter_and_warn_unresolved() {
    use muz_score::align_lyrics_to_events;
    use muz_types::TrackBinding;

    let meter = Meter { beats: 4, unit: 4 };
    let bar = meter.bar_ticks();
    let eighth = ScoreTick(CANONICAL_PPQ / 2);
    let spine = FormSpine {
        sections: vec![SectionSpine {
            id: "verse".into(),
            span: TickSpan {
                start: ScoreTick(0),
                end: bar,
            },
            meter,
            tempo: TempoCurve::ConstantBpm(120.0),
            harmony: Vec::new(),
            meter_changes: Vec::new(),
        }],
        ..FormSpine::default()
    };

    let events = vec![
        ScoreEvent::Voicing {
            voicing_id: DefId(1),
            at: ScoreTick(0),
            dur: eighth,
            tones: vec![ToneAtom {
                id: DefId(1),
                pitch: PitchSpec::Midi(64.0),
                velocity: 0.9,
                tie_from: None,
            }],
            gate: 1.0,
        },
        ScoreEvent::Voicing {
            voicing_id: DefId(2),
            at: eighth,
            dur: eighth,
            tones: vec![ToneAtom {
                id: DefId(2),
                pitch: PitchSpec::Midi(67.0),
                velocity: 0.9,
                tie_from: None,
            }],
            gate: 1.0,
        },
    ];

    // 1. Plain English `lyrics "a-bout"` placed with unstressed "a-" on Downbeat and
    //    stressed "bout" on Offbeat -> track-named check resolves to `lead_vox` and catches inversion.
    let inverted_part = PartScore {
        part_id: "lead_vox".into(),
        events: events.clone(),
        syllables: align_lyrics_to_events("a-bout", &events, bar, ScoreTick(0)),
    };
    let inverted_tones = lower_part(&inverted_part, &spine).unwrap();
    let tracks = vec![
        TrackBinding {
            track_id: "vocal".into(),
            part_id: Some("lead_vox".into()),
            instrument_node: None,
            insert_nodes: Vec::new(),
            output_bus: "master".into(),
            send_gain_db: 0.0,
            pan: 0.0,
            solo: false,
            extra_sends: Vec::new(),
        },
        TrackBinding {
            track_id: "empty_trk".into(),
            part_id: None,
            instrument_node: None,
            insert_nodes: Vec::new(),
            output_bus: "master".into(),
            send_gain_db: 0.0,
            pan: 0.0,
            solo: false,
            extra_sends: Vec::new(),
        },
    ];
    let compass = GateRule::PitchRange {
        bound: GateBound::window(60.0, 72.0),
    };
    let decls = vec![
        GateDecl::new(
            "vocal",
            vec![GateRule::Prosody { max_phrase_s: 5.0 }, compass.clone()],
        ),
        // Unknown target with a score rule -> Fail
        GateDecl::new("ghost_track", vec![GateRule::Prosody { max_phrase_s: 5.0 }]),
        // Track binding with no part_id -> Fail
        GateDecl::new("empty_trk", vec![compass]),
        // Acoustic-only bus check must NOT trigger `target.unresolved`
        GateDecl::new(
            "master",
            vec![GateRule::TruePeak {
                bound: GateBound::at_most(-1.0),
                scope: GateScope::Any,
            }],
        ),
    ];

    let metrics = evaluate_static_gates_with_tracks(
        &decls,
        &tracks,
        &BTreeMap::from([("lead_vox".into(), compiled(inverted_part))]),
        &BTreeMap::from([("lead_vox".into(), (inverted_tones, vec![]))]),
        &spine,
    );

    let stress = find(&metrics, "prosody.stress_meter");
    assert_eq!(stress.target, "vocal");
    assert_eq!(stress.severity, GateSeverity::Warn);
    assert_eq!(stress.value, 1.0);
    assert_eq!(
        find(&metrics, "prosody.syllable_coda").severity,
        GateSeverity::Pass
    );
    let range = find(&metrics, "range");
    assert_eq!(range.target, "vocal");
    assert_eq!(range.severity, GateSeverity::Pass);

    let unresolved: Vec<&GateMetric> = metrics
        .iter()
        .filter(|m| m.gate_id == "target.unresolved")
        .collect();
    assert_eq!(unresolved.len(), 2);
    assert!(unresolved.iter().all(|m| m.severity == GateSeverity::Fail));
    assert_eq!(unresolved[0].target, "ghost_track");
    assert_eq!(
        unresolved[0].detail,
        Some(GateDetail::Unevaluated(GateUnevaluated::UnknownTarget))
    );
    assert_eq!(unresolved[1].target, "empty_trk");
    assert_eq!(
        unresolved[1].detail,
        Some(GateDetail::Unevaluated(GateUnevaluated::NoBoundPart))
    );

    // 2. Aligned English `lyrics "mu-sic"` (stressed Downbeat -> unstressed Offbeat) passes
    //    with `compared_stress=true` (Pass, NOT Info), and explicit stress-tagged lyrics
    //    `"AH0 AW1"` also catch inversion directly via `split_syllable_phones`.
    let aligned_part = PartScore {
        part_id: "lead_vox".into(),
        events: events.clone(),
        syllables: align_lyrics_to_events("mu-sic", &events, bar, ScoreTick(0)),
    };
    let aligned_tones = lower_part(&aligned_part, &spine).unwrap();
    let aligned_metrics = evaluate_static_gates_with_tracks(
        &decls[..1],
        &tracks,
        &BTreeMap::from([("lead_vox".into(), compiled(aligned_part))]),
        &BTreeMap::from([("lead_vox".into(), (aligned_tones, vec![]))]),
        &spine,
    );
    let aligned_stress = find(&aligned_metrics, "prosody.stress_meter");
    assert_eq!(aligned_stress.severity, GateSeverity::Pass);
    assert_eq!(aligned_stress.value, 0.0);

    let arpabet_part = PartScore {
        part_id: "lead_vox".into(),
        events: events.clone(),
        syllables: align_lyrics_to_events("AH0 AW1", &events, bar, ScoreTick(0)),
    };
    let arpabet_tones = lower_part(&arpabet_part, &spine).unwrap();
    let arpabet_metrics = evaluate_static_gates_with_tracks(
        &decls[..1],
        &tracks,
        &BTreeMap::from([("lead_vox".into(), compiled(arpabet_part))]),
        &BTreeMap::from([("lead_vox".into(), (arpabet_tones, vec![]))]),
        &spine,
    );
    let arpabet_stress = find(&arpabet_metrics, "prosody.stress_meter");
    assert_eq!(arpabet_stress.severity, GateSeverity::Warn);
    assert_eq!(arpabet_stress.value, 1.0);
}

/// Wall-clock bounds. They depend on the machine and its load, so they run only when asked
/// for: `cargo test -p muz-gates -- --ignored`, on an idle machine.
#[allow(non_snake_case)]
mod X_cli_timing {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    #[ignore = "wall-clock bound: run with --ignored on an idle machine"]
    fn X_cli_prosody_checks_a_64_bar_vocal_in_under_ten_milliseconds() {
        let (clean, spine) = vocal_fixture(64, "music");
        let clean_tones = lower_part(&clean, &spine).unwrap();
        let start = Instant::now();
        let metrics = check_part_prosody(&clean, &clean_tones, &spine, 3.0);
        let elapsed = start.elapsed();
        assert!(!metrics.is_empty());
        assert!(elapsed < Duration::from_millis(10), "{elapsed:?}");
    }
}

#[test]
fn baselines_identify_windows_rates_and_reference_audio() {
    let wave = sine(220.0, 0.2, 4800);
    let other = sine(440.0, 0.2, 4800);
    let rules = [GateDecl::new(
        "mix",
        vec![GateRule::StemNull {
            bound: GateBound::at_most(-120.0),
            scope: GateScope::Any,
        }],
    )];
    let run = |reference: &[f32]| {
        evaluate_acoustic_gates(
            &rules,
            "mix",
            None,
            &wave,
            &wave,
            RATE,
            Some((reference, reference)),
        )
    };
    let saved = run(&wave);
    let mut same = run(&wave);
    attach_baseline_deltas("p", &mut same, "p", &saved).unwrap();
    assert_eq!(same[0].baseline_delta, Some(0.0));
    let mut without_scope = saved.clone();
    without_scope[0].analysis = None;
    assert_eq!(
        attach_baseline_deltas("p", &mut same, "p", &without_scope).unwrap(),
        [ScopeChange::MissingAnalysis]
    );
    assert!(same[0].baseline_delta.is_none());
    without_scope[0].target = "different".into();
    assert!(
        attach_baseline_deltas("p", &mut same, "p", &without_scope)
            .unwrap()
            .is_empty()
    );
    let mut changed = run(&other);
    for field in [0, 1, 2] {
        let mut m = same[0].clone();
        let analysis = m.analysis.as_mut().unwrap();
        match field {
            0 => analysis.start_frame += 1,
            1 => analysis.frames += 1,
            _ => analysis.sample_rate = 44_100,
        }
        changed.push(m);
    }
    let mut section = same[0].clone();
    section.section = Some("first#1".into());
    changed.push(section);
    changed.push(changed[2].clone());
    let diffs = attach_baseline_deltas("p", &mut changed, "p", &saved).unwrap();
    assert_eq!(
        diffs,
        [
            ScopeChange::Section(None, Some("first#1".into())),
            ScopeChange::SampleRate(RATE, 44_100),
            ScopeChange::StartFrame(0, 1),
            ScopeChange::Frames(4800, 4801),
            ScopeChange::Settings,
        ]
    );
    assert!(changed.iter().all(|m| m.baseline_delta.is_none()));
}

#[test]
fn repeated_measurements_must_agree_and_missing_values_cannot_compare() {
    let m = GateMetric::new("crest", "mix", 8.0, GateSeverity::Pass);
    let mut another = m.clone();
    another.threshold = Some(11.0);
    another.severity = GateSeverity::Fail;
    let mut current = [m.clone(), another.clone()];
    let mut saved = current.clone();
    attach_baseline_deltas("p", &mut current, "p", &saved).unwrap();
    assert!(current.iter().all(|r| r.baseline_delta == Some(0.0)));
    saved[1].value = 9.0;
    assert!(matches!(
        attach_baseline_deltas("p", &mut current, "p", &saved),
        Err(ComparisonError::Ambiguous {
            run: "baseline",
            ..
        })
    ));
    assert!(
        current
            .iter()
            .all(|r| r.baseline_delta.is_none() && r.value == 8.0)
    );
    assert!(matches!(
        attach_baseline_deltas("p", &mut saved, "p", &current),
        Err(ComparisonError::Ambiguous { run: "current", .. })
    ));
    for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        another.value = value;
        attach_baseline_deltas("p", &mut current, "p", &[another.clone()]).unwrap();
        assert!(current.iter().all(|r| r.baseline_delta.is_none()));
    }
    another.value = 0.0;
    another.detail = Some(GateDetail::Unevaluated(GateUnevaluated::NoReference));
    attach_baseline_deltas("p", &mut current, "p", &[another]).unwrap();
    assert!(current.iter().all(|r| r.baseline_delta.is_none()));
}

fn compiled(part: PartScore) -> std::sync::Arc<muz_score::CompiledPart> {
    muz_score::CompiledPart::from_score(part, muz_types::VoiceMode::Poly).into()
}
