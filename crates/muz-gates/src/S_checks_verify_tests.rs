//! Variations on the acoustic-check defects: renders that leave a measurement
//! undefined must fail the rule, not pass it on a stand-in number.

use super::*;
use muz_types::GateScope;
use std::f64::consts::TAU;

const RATE: u32 = 48_000;

fn sine(hz: f64, amplitude: f64, frames: usize) -> Vec<f32> {
    (0..frames)
        .map(|i| (amplitude * (TAU * hz * i as f64 / f64::from(RATE)).sin()) as f32)
        .collect()
}

fn reason(metric: &GateMetric) -> Option<GateUnevaluated> {
    match metric.detail {
        Some(GateDetail::Unevaluated(reason)) => Some(reason),
        _ => None,
    }
}

/// One rule of every acoustic kind that silence leaves undefined, each with a
/// bound that any number would satisfy.
fn permissive_rules() -> Vec<GateRule> {
    let wide = GateBound::window(-1.0e9, 1.0e9);
    let scope = GateScope::Any;
    vec![
        GateRule::Lufs {
            bound: wide,
            scope: scope.clone(),
        },
        GateRule::Lra {
            bound: wide,
            scope: scope.clone(),
        },
        GateRule::CrestFactor {
            bound: wide,
            scope: scope.clone(),
        },
        GateRule::LtasBand {
            low_hz: 60.0,
            high_hz: 200.0,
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
    ]
}

/// K7 variation: digital silence has no loudness range, crest, mid/side ratio,
/// band share or sub correlation. Each of those rules fails as not finite;
/// before, they read 0 dB, 0 LU, -240 dB or a correlation of 0 and passed.
#[test]
fn silence_fails_every_rule_it_leaves_undefined() {
    let silent = vec![0.0_f32; RATE as usize];
    let rules = permissive_rules();
    let count = rules.len();
    let decls = [GateDecl::new("master", rules)];
    let metrics = evaluate_acoustic_gates(&decls, "master", None, &silent, &silent, RATE, None);
    assert_eq!(metrics.len(), count);
    for m in &metrics {
        assert_eq!(m.severity, GateSeverity::Fail, "{m:?}");
        assert_eq!(reason(m), Some(GateUnevaluated::NotFinite), "{m:?}");
    }
}

/// A sounding render keeps finite values for the same rules, including an
/// empty band (the floor) and a hard-panned channel's absent correlation.
#[test]
fn a_sounding_render_measures_every_rule() {
    let tone = sine(1000.0, 0.3, RATE as usize * 4);
    let rules = permissive_rules();
    let decls = [GateDecl::new("master", rules)];
    let metrics = evaluate_acoustic_gates(&decls, "master", None, &tone, &tone, RATE, None);
    for m in &metrics {
        assert_eq!(m.severity, GateSeverity::Pass, "{m:?}");
        assert!(m.value.is_finite(), "{m:?}");
    }

    // One silent channel: the correlation is undefined, not zero.
    let silent = vec![0.0_f32; tone.len()];
    let decls = [GateDecl::new(
        "master",
        vec![GateRule::SubMonoCorr {
            cutoff_hz: 2000.0,
            bound: GateBound::at_most(0.5),
            scope: GateScope::Any,
        }],
    )];
    let metrics = evaluate_acoustic_gates(&decls, "master", None, &tone, &silent, RATE, None);
    assert_eq!(metrics[0].severity, GateSeverity::Fail);
    assert_eq!(reason(&metrics[0]), Some(GateUnevaluated::NotFinite));
}

/// K7 variation: an empty render cannot be measured, so even a peak ceiling
/// fails instead of passing on the floor.
#[test]
fn an_empty_render_fails_as_invalid_audio() {
    let decls = [GateDecl::new(
        "master",
        vec![
            GateRule::TruePeak {
                bound: GateBound::at_most(-1.0),
                scope: GateScope::Any,
            },
            GateRule::StemNull {
                bound: GateBound::at_most(-90.0),
                scope: GateScope::Any,
            },
        ],
    )];
    let metrics = evaluate_acoustic_gates(&decls, "master", None, &[], &[], RATE, Some((&[], &[])));
    assert_eq!(metrics.len(), 2);
    for m in &metrics {
        assert_eq!(m.severity, GateSeverity::Fail, "{m:?}");
        assert_eq!(reason(m), Some(GateUnevaluated::InvalidAudio), "{m:?}");
    }
}
