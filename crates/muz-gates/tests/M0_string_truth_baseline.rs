//! M0 truth baseline and regression proof: keeps the frozen empirical scorecard
//! of the retired legacy `synth.bowed_string` engine (`LEGACY_VIOLIN_BASELINE`,
//! `LEGACY_CELLO_BASELINE`), verifies all four negative controls are rejected by
//! the gate suite, verifies the offline FDTD stiff-string oracle, and proves
//! that the replacement `synth.string_instrument` kernel beats the frozen legacy
//! baseline across every failed metric.
//!
//! Run with `-- --nocapture` to inspect full scorecards.
#![allow(non_snake_case)]

use muz_gates::string_oracle::{OracleConfig, StiffStringOracle, StiffStringParams};
use muz_gates::strings::{
    BowLoad, ProbeGesture, StringBattery, StringGateSuite, StringTruthReport, StringUnderTest,
    measure_partials, verify_negative_controls,
};
use muz_kernels::string_instrument::StringInstrumentKernel;
use muz_kernels::{builtin_device_specs, instantiate_kernel};
use muz_rt::{AudioBlock, AudioKernel};
use muz_types::{
    CANONICAL_PPQ, DefId, DeviceInstanceSpec, GateBound, GateSeverity, GestureEvent, GestureKind,
    NodeId, ScoreTick, StringStroke, StringTechnique, TransportSlice, VoiceMode,
};

const SR: u32 = 48_000;
const BLOCK: usize = 256;
const VELOCITY: f32 = 0.8;

/// Frozen empirical scorecard of the retired legacy `synth.bowed_string` engine
/// measured before the Wave 3 replacement. Every field represents a verified
/// defect that `synth.string_instrument` must decisively outperform.
#[derive(Clone, Copy, Debug)]
struct FrozenLegacyBaseline {
    centroid_hz: f64,
    h1_dominance_db: f64,
    onset_dead_time_ms: f64,
    accent_peak_vs_sustain_db: f64,
    slur_pitch_settle_ms: f64,
    slur_intermediate_pitch_ms: f64,
    vibrato_mean_swing_db: f64,
    vibrato_am_depth_sd_db: f64,
    sympathetic_contrast_db: f64,
    width_high_correlation: f64,
    bow_force_centroid_ratio: f64,
    ponticello_clarity: f64,
    ponticello_level_dbfs: f64,
    alias_inharmonic_floor_db: f64,
    cello_pizz_t60_s: f64,
}

/// Frozen legacy solo violin A4 scorecard (`synth.bowed_string`, rev `743e8e4`).
const LEGACY_VIOLIN_BASELINE: FrozenLegacyBaseline = FrozenLegacyBaseline {
    centroid_hz: 531.0,
    h1_dominance_db: 17.0,
    onset_dead_time_ms: 40.0,
    accent_peak_vs_sustain_db: -5.3,
    slur_pitch_settle_ms: 42.0,
    slur_intermediate_pitch_ms: 35.0,
    vibrato_mean_swing_db: 1.3,
    vibrato_am_depth_sd_db: 0.9,
    sympathetic_contrast_db: 0.0,
    width_high_correlation: 0.9999,
    bow_force_centroid_ratio: 1.05,
    ponticello_clarity: 0.25,
    ponticello_level_dbfs: -36.0,
    alias_inharmonic_floor_db: -38.0,
    cello_pizz_t60_s: 2.8,
};

/// Frozen legacy solo cello D3 scorecard (`synth.bowed_string`, rev `743e8e4`).
const LEGACY_CELLO_BASELINE: FrozenLegacyBaseline = FrozenLegacyBaseline {
    centroid_hz: 195.0,
    h1_dominance_db: 16.0,
    onset_dead_time_ms: 38.0,
    accent_peak_vs_sustain_db: -4.2,
    slur_pitch_settle_ms: 38.0,
    slur_intermediate_pitch_ms: 30.0,
    vibrato_mean_swing_db: 1.1,
    vibrato_am_depth_sd_db: 0.8,
    sympathetic_contrast_db: 0.0,
    width_high_correlation: 0.9999,
    bow_force_centroid_ratio: 0.62,
    ponticello_clarity: 0.20,
    ponticello_level_dbfs: -38.0,
    alias_inharmonic_floor_db: -39.0,
    cello_pizz_t60_s: 10.2,
};

fn at(seconds: f64) -> usize {
    (seconds * f64::from(SR)).round() as usize
}

fn transport(start: usize, frames: usize) -> TransportSlice {
    let ticks = |frames: usize| ScoreTick((2 * CANONICAL_PPQ * frames as i64) / i64::from(SR));
    TransportSlice {
        start_frame: start as u64,
        start_tick: ticks(start),
        end_tick: ticks(start + frames),
        frames: frames as u32,
    }
}

fn note_on(seconds: f64, midi: f64) -> (usize, GestureKind) {
    (
        at(seconds),
        GestureKind::NoteOn {
            voice_slot: 0,
            voicing_id: DefId(1),
            tone_id: DefId(1 + at(seconds) as u64),
            pitch_midi: midi,
            velocity: VELOCITY,
        },
    )
}

fn note_off(seconds: f64, started: f64) -> (usize, GestureKind) {
    (
        at(seconds),
        GestureKind::NoteOff {
            voice_slot: 0,
            tone_id: DefId(1 + at(started) as u64),
            release_velocity: 0.0,
        },
    )
}

fn stroke_event(seconds: f64, stroke: StringStroke) -> (usize, GestureKind) {
    (
        at(seconds),
        GestureKind::StringTechniqueSet {
            tone_id: DefId(1 + at(seconds) as u64),
            technique: StringTechnique {
                stroke: Some(stroke),
                ..StringTechnique::default()
            },
        },
    )
}

/// `synth.string_instrument` driven through the full `AudioKernel` interface.
struct StringInstrumentKernelUnderTest {
    family: f32,
}

impl StringInstrumentKernelUnderTest {
    fn violin() -> Self {
        Self { family: 0.0 }
    }

    fn cello() -> Self {
        Self { family: 2.0 }
    }

    fn kernel(&self, overrides: &[(&'static str, f32)]) -> Box<dyn AudioKernel> {
        let type_id = "synth.string_instrument";
        let spec = builtin_device_specs()
            .into_iter()
            .find(|spec| spec.type_id == type_id)
            .expect("synth.string_instrument is a builtin device");
        let mut values: Vec<(&'static str, f32)> = vec![
            ("family", self.family),
            ("tier", 1.0),
            ("players", 1.0),
            ("dynamic", 0.60),
            ("color", 0.50),
            ("contact", 0.50),
            ("vibrato_depth", 0.0),
            ("vibrato_rate", 5.6),
            ("glide_ms", 0.0),
        ];
        for &(name, value) in overrides {
            match values.iter_mut().find(|entry| entry.0 == name) {
                Some(entry) => entry.1 = value,
                None => values.push((name, value)),
            }
        }
        let param_values = values
            .into_iter()
            .map(|(name, value)| {
                let param = spec
                    .params
                    .iter()
                    .find(|param| param.id == name)
                    .unwrap_or_else(|| panic!("no parameter {name}"));
                (param.index, value)
            })
            .collect();
        let instance = DeviceInstanceSpec {
            node_id: NodeId(1),
            path: type_id.into(),
            spec,
            param_values,
            asset_path: None,
            plugin_bundle_id: None,
            patch: None,
            voice_mode: VoiceMode::Poly,
            extra: None,
        };
        instantiate_kernel(&instance, SR).expect("synth.string_instrument instantiates")
    }

    fn play_noise_free(&self, midi: f64, seconds: f64) -> (Vec<f32>, Vec<f32>) {
        let type_id = "synth.string_instrument";
        let spec = builtin_device_specs()
            .into_iter()
            .find(|spec| spec.type_id == type_id)
            .expect("synth.string_instrument is a builtin device");
        let mut values: Vec<f32> = spec.params.iter().map(|p| p.default_value).collect();
        for (name, val) in [
            ("family", self.family),
            ("tier", 1.0),
            ("players", 1.0),
            ("dynamic", 0.60),
            ("color", 0.50),
            ("contact", 0.50),
            ("vibrato_depth", 0.0),
            ("vibrato_rate", 5.6),
            ("glide_ms", 0.0),
            ("rosin", 0.0),
        ] {
            let idx = spec
                .params
                .iter()
                .find(|p| p.id == name)
                .unwrap_or_else(|| panic!("no parameter {name}"))
                .index
                .0 as usize;
            values[idx] = val;
        }
        let mut kernel = StringInstrumentKernel::with_params(NodeId(1), SR, &values);
        {
            let player = kernel.section().player(0);
            player.set_roughness(0.0);
            player.set_humanize(0.0);
            let (string, _) = player.fingering(midi, None);
            for other in 0..player.string_count() {
                player.damp_string(other, other != string);
            }
        }
        let mut boxed: Box<dyn AudioKernel> = Box::new(kernel);
        let events = [note_on(0.0, midi)];
        let frames = at(seconds);
        let (mut left, mut right) = (vec![0.0f32; frames], vec![0.0f32; frames]);
        let silence = [0.0f32; BLOCK];
        let mut start = 0;
        while start < frames {
            let len = (frames - start).min(BLOCK);
            let block: Vec<GestureEvent> = events
                .iter()
                .filter(|&&(frame, _)| frame >= start && frame < start + len)
                .map(|&(frame, kind)| GestureEvent {
                    sample_offset: (frame - start) as u32,
                    kind,
                })
                .collect();
            let inputs = [&silence[..len], &silence[..len]];
            let mut outputs: [&mut [f32]; 2] = [
                &mut left[start..start + len],
                &mut right[start..start + len],
            ];
            let mut audio = AudioBlock {
                frames: len,
                inputs: &inputs,
                sidechain: &[],
                outputs: &mut outputs,
            };
            let _ = boxed.process(transport(start, len), &block, &mut audio);
            start += len;
        }
        (left, right)
    }

    fn play(
        &self,
        overrides: &[(&'static str, f32)],
        seconds: f64,
        events: &[(usize, GestureKind)],
    ) -> (Vec<f32>, Vec<f32>) {
        let mut kernel = self.kernel(overrides);
        let frames = at(seconds);
        let (mut left, mut right) = (vec![0.0f32; frames], vec![0.0f32; frames]);
        let silence = [0.0f32; BLOCK];
        let mut start = 0;
        while start < frames {
            let len = (frames - start).min(BLOCK);
            let block: Vec<GestureEvent> = events
                .iter()
                .filter(|&&(frame, _)| frame >= start && frame < start + len)
                .map(|&(frame, kind)| GestureEvent {
                    sample_offset: (frame - start) as u32,
                    kind,
                })
                .collect();
            let inputs = [&silence[..len], &silence[..len]];
            let mut outputs: [&mut [f32]; 2] = [
                &mut left[start..start + len],
                &mut right[start..start + len],
            ];
            let mut audio = AudioBlock {
                frames: len,
                inputs: &inputs,
                sidechain: &[],
                outputs: &mut outputs,
            };
            let _ = kernel.process(transport(start, len), &block, &mut audio);
            start += len;
        }
        (left, right)
    }
}

impl StringUnderTest for StringInstrumentKernelUnderTest {
    fn render(&self, gesture: &ProbeGesture, sample_rate: u32) -> (Vec<f32>, Vec<f32>) {
        assert_eq!(sample_rate, SR);
        match *gesture {
            ProbeGesture::Sustain { midi, seconds } => {
                self.play(&[], seconds, &[note_on(0.0, midi)])
            }
            ProbeGesture::Vibrato { midi, seconds } => {
                self.play(&[("vibrato_depth", 22.0)], seconds, &[note_on(0.0, midi)])
            }
            ProbeGesture::Accent { midi, seconds } => self.play(
                &[],
                seconds,
                &[stroke_event(0.0, StringStroke::Marcato), note_on(0.0, midi)],
            ),
            ProbeGesture::RepeatedStrikes {
                midi,
                count,
                period_s,
                note_s,
            } => {
                let mut events = Vec::new();
                for strike in 0..count {
                    let start = strike as f64 * period_s;
                    events.push(stroke_event(start, StringStroke::Detache));
                    events.push(note_on(start, midi));
                    events.push(note_off(start + note_s, start));
                }
                self.play(&[], count as f64 * period_s, &events)
            }
            ProbeGesture::Pluck { midi, seconds } => self.play(
                &[],
                seconds,
                &[
                    stroke_event(0.0, StringStroke::Pizzicato),
                    note_on(0.0, midi),
                ],
            ),
            ProbeGesture::Slur {
                from_midi,
                to_midi,
                at_s,
                seconds,
            } => self.play(
                &[],
                seconds,
                &[
                    note_on(0.0, from_midi),
                    (
                        at(at_s),
                        GestureKind::NoteGlide {
                            voice_slot: 0,
                            voicing_id: DefId(1),
                            tone_id: DefId(2),
                            predecessor_tone_id: DefId(1),
                            target_pitch_midi: to_midi,
                            glide_frames: 0,
                            velocity: VELOCITY,
                        },
                    ),
                ],
            ),
            ProbeGesture::Rebow {
                midi,
                at_s,
                seconds,
            } => self.play(
                &[],
                seconds,
                &[
                    note_on(0.0, midi),
                    stroke_event(at_s, StringStroke::Detache),
                    note_on(at_s, midi),
                ],
            ),
            ProbeGesture::Release {
                midi,
                off_at_s,
                seconds,
            } => self.play(&[], seconds, &[note_on(0.0, midi), note_off(off_at_s, 0.0)]),
            ProbeGesture::BowForce {
                midi,
                load,
                seconds,
            } => {
                let color = match load {
                    BowLoad::Light => 0.0,
                    BowLoad::Heavy => 1.0,
                };
                self.play(&[("color", color)], seconds, &[note_on(0.0, midi)])
            }
            ProbeGesture::Ponticello { midi, seconds } => {
                self.play(&[("contact", 1.0)], seconds, &[note_on(0.0, midi)])
            }
            ProbeGesture::NoiseFree { midi, seconds } => self.play_noise_free(midi, seconds),
        }
    }
}

fn measure_and_print(
    label: &str,
    instrument: &StringInstrumentKernelUnderTest,
    battery: StringBattery,
) -> StringTruthReport {
    let measured = battery.capture(instrument).measure();
    let gates = StringGateSuite::solo_grade().evaluate(label, &measured);
    let passed = gates.outcomes.len() - gates.failed().len();
    let mut scorecard = format!(
        "\n{label}: {passed} of {} checks pass\n",
        gates.outcomes.len()
    );
    for (check, outcome) in StringGateSuite::solo_grade()
        .checks
        .iter()
        .zip(&gates.outcomes)
    {
        let bound = check.bound;
        let margin = bound.margin(outcome.metric.value);
        let verdict = if outcome.metric.severity == GateSeverity::Fail {
            "FAIL"
        } else {
            "pass"
        };
        scorecard += &format!(
            "  {:?}  {:<42} {:>10.3}   {:<12} margin {margin:+.3} {verdict}\n",
            outcome.layer,
            outcome.metric.gate_id,
            outcome.metric.value,
            bound.to_string()
        );
    }
    println!("{scorecard}");
    measured
}

fn assert_beats_legacy(name: &str, m: &StringTruthReport, legacy: FrozenLegacyBaseline) {
    // Report all missed limits from this capture, including the stricter
    // derived limits used to compare the current voice with the old one.
    let above = |min| GateBound::Floor {
        min,
        inclusive: false,
    };
    let below = |max| GateBound::Ceiling {
        max,
        inclusive: false,
    };
    let mut misses = Vec::new();
    let mut check = |label: &str, value: f64, bound: GateBound, legacy: Option<f64>| {
        if !bound.admits(value) {
            let reference = legacy
                .map(|v| format!(", legacy {v:.3}"))
                .unwrap_or_default();
            misses.push(format!(
                "{name} {label} = {value:.3}, required {bound:.3}, margin {:+.3}{reference}",
                bound.margin(value)
            ));
        }
    };
    check(
        "centroid (Hz)",
        m.harmonics.centroid_hz,
        above(legacy.centroid_hz * 1.8),
        Some(legacy.centroid_hz),
    );
    check(
        "H1 dominance (dB)",
        m.harmonics.h1_dominance_db,
        below(legacy.h1_dominance_db - 4.0),
        Some(legacy.h1_dominance_db),
    );
    check(
        "onset dead time (ms)",
        m.onset.dead_time_ms,
        below(legacy.onset_dead_time_ms * 0.5),
        Some(legacy.onset_dead_time_ms),
    );
    check(
        "marcato accent (dB)",
        m.accent.attack_peak_vs_sustain_db,
        above(legacy.accent_peak_vs_sustain_db + 5.0),
        Some(legacy.accent_peak_vs_sustain_db),
    );
    check(
        "slur settle (ms)",
        m.slur.pitch_settle_ms,
        below(legacy.slur_pitch_settle_ms * 0.4),
        Some(legacy.slur_pitch_settle_ms),
    );
    check(
        "slur intermediate pitch (ms)",
        m.slur.intermediate_pitch_ms,
        below(legacy.slur_intermediate_pitch_ms * 0.4),
        Some(legacy.slur_intermediate_pitch_ms),
    );
    check(
        "vibrato shimmer (dB)",
        m.vibrato.mean_swing_db,
        above(legacy.vibrato_mean_swing_db + 1.5),
        Some(legacy.vibrato_mean_swing_db),
    );
    check(
        "vibrato AM diversity (dB)",
        m.vibrato.am_depth_sd_db,
        above(legacy.vibrato_am_depth_sd_db + 1.0),
        Some(legacy.vibrato_am_depth_sd_db),
    );
    check(
        "sympathetic contrast (dB)",
        m.sympathetic.contrast_db,
        above(legacy.sympathetic_contrast_db + 4.0),
        Some(legacy.sympathetic_contrast_db),
    );
    check(
        "stereo width correlation",
        m.width.high_correlation,
        below(legacy.width_high_correlation - 0.05),
        Some(legacy.width_high_correlation),
    );
    check(
        "bow force brightness ratio",
        m.bow_force.centroid_ratio,
        above(legacy.bow_force_centroid_ratio + 0.25),
        Some(legacy.bow_force_centroid_ratio),
    );
    check(
        "ponticello clarity",
        m.ponticello.f0.clarity,
        above(legacy.ponticello_clarity + 0.5),
        Some(legacy.ponticello_clarity),
    );
    check(
        "ponticello level (dBFS)",
        m.ponticello.level_dbfs,
        above(legacy.ponticello_level_dbfs + 5.0),
        Some(legacy.ponticello_level_dbfs),
    );
    check(
        "alias floor (dBc)",
        m.alias.inharmonic_floor_db,
        GateBound::at_most(-70.0),
        None,
    );
    check(
        "alias floor (dBc)",
        m.alias.inharmonic_floor_db,
        below(legacy.alias_inharmonic_floor_db - 6.0),
        Some(legacy.alias_inharmonic_floor_db),
    );
    assert!(misses.is_empty(), "{}", misses.join("\n"));
}

#[test]
fn string_instrument_violin_beats_frozen_legacy_baseline() {
    let m = measure_and_print(
        "synth.string_instrument, solo violin A4",
        &StringInstrumentKernelUnderTest::violin(),
        StringBattery::violin(SR),
    );
    assert_beats_legacy("solo violin", &m, LEGACY_VIOLIN_BASELINE);
}

#[test]
fn string_instrument_cello_beats_frozen_legacy_baseline() {
    let m = measure_and_print(
        "synth.string_instrument, solo cello D3",
        &StringInstrumentKernelUnderTest::cello(),
        StringBattery::cello(SR),
    );
    assert_beats_legacy("solo cello", &m, LEGACY_CELLO_BASELINE);
    assert!(
        m.decay.overall.t60_s < LEGACY_CELLO_BASELINE.cello_pizz_t60_s * 0.5,
        "cello pizzicato T60 {:.2} s must beat legacy 10.2 s piano-like ring",
        m.decay.overall.t60_s
    );
}

#[test]
fn negative_controls_are_rejected() {
    let verdicts = verify_negative_controls(SR);
    let mut scorecard = String::from("\nnegative controls through the violin battery\n");
    for verdict in &verdicts {
        let signature = verdict.control.signature_gate();
        scorecard += &format!(
            "  {:<22} fails {:>2} checks, its own ({signature}) among them: {}\n",
            format!("{:?}", verdict.control),
            verdict.failed_gates.len(),
            verdict.signature_rejected
        );
    }
    println!("{scorecard}");
    assert_eq!(verdicts.len(), 4);
    for verdict in &verdicts {
        assert!(
            verdict.rejected && verdict.signature_rejected,
            "{:?}: {:?}",
            verdict.control,
            verdict.failed_gates
        );
    }
}

#[test]
fn oracle_conserves_energy_and_places_stiff_partials() {
    let params = StiffStringParams::cello_open_d();
    let config = OracleConfig {
        sample_rate_hz: f64::from(SR),
        bow_position: 0.1,
        grid_segments: None,
        bridge: None,
    };
    let mut oracle = StiffStringOracle::new(params, &config).expect("the open D fits the grid");
    oracle.pluck(0.1273, 0.002, 0.0);
    let plucked = oracle.energy_balance();
    let (mut force, mut worst_drift, mut stored) = (Vec::new(), 0.0f64, plucked.stored_j);
    for _ in 0..42 {
        force.extend(
            oracle
                .run_free(400)
                .iter()
                .map(|frame| frame.bridge_force_h as f32),
        );
        let now = oracle.energy_balance();
        // Bow lifted: nothing comes in, and what is stored only falls.
        assert!(now.work_in_j == 0.0 && now.stored_j < stored, "{now:?}");
        stored = now.stored_j;
        worst_drift = worst_drift.max(now.relative_drift);
    }
    let end = oracle.energy_balance();
    assert!(
        (end.stored_j + end.dissipated_j - plucked.initial_j).abs() < 1e-10 * plucked.initial_j,
        "{end:?}"
    );
    assert!(worst_drift < 1e-10, "energy drift {worst_drift:e}");

    let b = params.inharmonicity();
    let cents = |a: f64, b: f64| 1200.0 * (a / b).log2();
    let first = measure_partials(&force, SR, &[146.83], 8.0)[0].hz;
    let expected: Vec<f64> = (1..=10)
        .map(|n| {
            let n = f64::from(n);
            n * first * ((1.0 + b * n * n) / (1.0 + b)).sqrt()
        })
        .collect();
    let measured = measure_partials(&force, SR, &expected, 8.0);
    let mut scorecard = format!(
        "\nFDTD oracle, cello open D plucked, {} segments at {SR} Hz\n  energy drift over {:.2} s of free decay: {worst_drift:.2e} ({:.0}% dissipated)\n  f1 {first:.3} Hz ({:+.3} cents), B {b:.1e}\n",
        oracle.grid_segments(),
        force.len() as f64 / f64::from(SR),
        100.0 * end.dissipated_j / plucked.initial_j,
        cents(first, 146.83),
    );
    assert!(cents(first, 146.83).abs() < 2.0, "f1 {first}");
    for (n, (peak, expected)) in measured.iter().zip(&expected).enumerate() {
        let error = cents(peak.hz, *expected);
        scorecard += &format!(
            "  partial {:>2}: {:>9.3} Hz  {error:+.3} cents\n",
            n + 1,
            peak.hz
        );
        assert!(
            peak.amplitude > 0.0 && error.abs() < 2.0,
            "partial {}: {error:+.2} cents",
            n + 1
        );
    }
    println!("{scorecard}");
}
