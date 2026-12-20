//! `check` declarations: lowering is total and strict, written comparators
//! survive, and a false assertion is a recorded result rather than a compile error.
#![allow(non_snake_case)]

use muz_score::{CompiledWorkspace, compile_source_str};
use muz_types::{
    CANONICAL_PPQ, Diagnostic, DiagnosticSeverity, GateBound, GateCompareOp, GateRule, GateScope,
};

const BASE: &str = "piece checks
meter 4/4
tempo 120bpm
key C major
form a:2 b:1

part lead in a : Poly {
  score {
    | c4:q e4:q g4:q c5:q | [d4 f4 a4]:h b4:h |
  }
}

track lead_trk = lead -> synth.studio() -> mix_bus @ -6.0dB
bus mix_bus = [fx.hp()] -> master @ -1.0dB
";

fn compile(checks: &str) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
    compile_source_str("checks.mz", &format!("{BASE}{checks}\n"))
}

/// The rules of the single declaration in `checks`.
fn rules(checks: &str) -> Vec<GateRule> {
    let ws = compile(checks).unwrap_or_else(|errs| panic!("`{checks}` failed: {errs:#?}"));
    assert_eq!(ws.topology.gates.len(), 1, "{checks}");
    ws.topology.gates[0].rules.clone()
}

/// `(code, source text under the span)` of every error for `checks`.
fn errors(checks: &str) -> Vec<(String, String)> {
    let src = format!("{BASE}{checks}\n");
    let Err(errs) = compile_source_str("checks.mz", &src) else {
        panic!("`{checks}` compiled");
    };
    errs.iter()
        .map(|d| {
            assert_eq!(d.severity, DiagnosticSeverity::Error);
            assert_eq!(d.file, "checks.mz");
            let at = &src[d.span.start as usize..d.span.end as usize];
            (d.code.to_string(), at.to_owned())
        })
        .collect()
}

/// The single error for `checks`: its code, the text it points at, its message.
fn error(checks: &str) -> (String, String) {
    let found = errors(checks);
    assert_eq!(found.len(), 1, "`{checks}`: {found:?}");
    found.into_iter().next().unwrap()
}

fn expect(checks: &str, code: &str, at: &str) {
    assert_eq!(error(checks), (code.to_owned(), at.to_owned()), "{checks}");
}

const ANY: GateScope = GateScope::Any;

fn ceiling(max: f64) -> GateBound {
    GateBound::Ceiling {
        max,
        inclusive: false,
    }
}

fn floor(min: f64) -> GateBound {
    GateBound::Floor {
        min,
        inclusive: false,
    }
}

/// K1: the operator that was written decides the direction, for every rule.
#[test]
fn written_comparators_survive_lowering() {
    assert_eq!(
        rules("check master: lra(> 6LU), true_peak(> -20dBTP), crest(< 10dB)"),
        [
            GateRule::Lra {
                bound: floor(6.0),
                scope: ANY,
            },
            GateRule::TruePeak {
                bound: floor(-20.0),
                scope: ANY,
            },
            GateRule::CrestFactor {
                bound: ceiling(10.0),
                scope: ANY,
            },
        ]
    );
    assert_eq!(
        rules("check master: lra(< 8.5LU), true_peak(<= -1.0dBTP), crest(>= 8dB)"),
        [
            GateRule::Lra {
                bound: ceiling(8.5),
                scope: ANY,
            },
            GateRule::TruePeak {
                bound: GateBound::at_most(-1.0),
                scope: ANY,
            },
            GateRule::CrestFactor {
                bound: GateBound::at_least(8.0),
                scope: ANY,
            },
        ]
    );
    assert_eq!(
        rules("check master: sub_mono_corr(< 150Hz, < 0.5), sub_mono_corr(120Hz, > 0.95)"),
        [
            GateRule::SubMonoCorr {
                cutoff_hz: 150.0,
                bound: ceiling(0.5),
                scope: ANY,
            },
            GateRule::SubMonoCorr {
                cutoff_hz: 120.0,
                bound: floor(0.95),
                scope: ANY,
            },
        ]
    );
    // A percentage is a correlation too.
    let percent = rules("check master: sub_mono_corr(< 150Hz, > 95%)");
    let GateRule::SubMonoCorr {
        bound: GateBound::Floor { min, .. },
        ..
    } = percent[0]
    else {
        panic!("{percent:?}");
    };
    assert!((min - 0.95).abs() < 1e-9, "{min}");
    assert_eq!(
        rules(
            "check master: lufs(< -10LUFS), lufs(> -30LUFS), ms_ratio(> 3dB), stem_null(< -90dB)"
        ),
        [
            GateRule::Lufs {
                bound: ceiling(-10.0),
                scope: ANY,
            },
            GateRule::Lufs {
                bound: floor(-30.0),
                scope: ANY,
            },
            GateRule::MidSideRatio {
                bound: floor(3.0),
                scope: ANY,
            },
            GateRule::StemNull {
                bound: ceiling(-90.0),
                scope: ANY,
            },
        ]
    );
    assert_eq!(
        rules("check lead: range(> C4), range(<= C6)"),
        [
            GateRule::PitchRange { bound: floor(60.0) },
            GateRule::PitchRange {
                bound: GateBound::at_most(84.0),
            },
        ]
    );
}

/// K2: a window is a window on every numeric rule, LRA included.
#[test]
fn windows_lower_to_windows_on_every_numeric_rule() {
    assert_eq!(
        rules(
            "check master: lufs(-14LUFS .. -10LUFS), lra(0.1LU .. 0.2LU), true_peak(-6dBTP .. -1dBTP), \
             crest(8dB .. 14dB), ltas(60Hz .. 200Hz, -24dB .. -6dB), ltas(2kHz .. 4kHz, < -12dB), \
             ms_ratio(-6dB .. 0dB), sub_mono_corr(150Hz, 0.9 .. 1.0), stem_null(-200dB .. -90dB)"
        ),
        [
            GateRule::Lufs {
                bound: GateBound::window(-14.0, -10.0),
                scope: ANY,
            },
            GateRule::Lra {
                bound: GateBound::window(0.1, 0.2),
                scope: ANY,
            },
            GateRule::TruePeak {
                bound: GateBound::window(-6.0, -1.0),
                scope: ANY,
            },
            GateRule::CrestFactor {
                bound: GateBound::window(8.0, 14.0),
                scope: ANY,
            },
            GateRule::LtasBand {
                low_hz: 60.0,
                high_hz: 200.0,
                bound: GateBound::window(-24.0, -6.0),
                scope: ANY,
            },
            GateRule::LtasBand {
                low_hz: 2000.0,
                high_hz: 4000.0,
                bound: ceiling(-12.0),
                scope: ANY,
            },
            GateRule::MidSideRatio {
                bound: GateBound::window(-6.0, 0.0),
                scope: ANY,
            },
            GateRule::SubMonoCorr {
                cutoff_hz: 150.0,
                bound: GateBound::window(0.9, 1.0),
                scope: ANY,
            },
            GateRule::StemNull {
                bound: GateBound::window(-200.0, -90.0),
                scope: ANY,
            },
        ]
    );
    assert_eq!(
        rules("check lead_trk: range(C4..C6)"),
        [GateRule::PitchRange {
            bound: GateBound::window(60.0, 84.0),
        }]
    );
    // A bound held in a name is the same bound.
    assert_eq!(
        rules("let compass = G3..F5\nlet ceiling_db = -1.0\ncheck lead: range(compass)"),
        [GateRule::PitchRange {
            bound: GateBound::window(55.0, 77.0),
        }]
    );
}

#[test]
fn score_rules_lower_with_documented_defaults_only_when_omitted() {
    assert_eq!(
        rules(
            "check lead: prosody, prosody(max_phrase = 4s), prosody(250ms), monophonic, \
             monophonic(1/32beats), monophonic(0.5), overrun, sample_overrun(), zone_coverage"
        ),
        [
            GateRule::Prosody { max_phrase_s: 5.5 },
            GateRule::Prosody { max_phrase_s: 4.0 },
            GateRule::Prosody { max_phrase_s: 0.25 },
            GateRule::Monophonic {
                max_overlap_ticks: 0,
            },
            GateRule::Monophonic {
                max_overlap_ticks: (CANONICAL_PPQ / 32) as u64,
            },
            GateRule::Monophonic {
                max_overlap_ticks: (CANONICAL_PPQ / 2) as u64,
            },
            GateRule::SampleOverrun,
            GateRule::SampleOverrun,
            GateRule::ZoneCoverage,
        ]
    );
}

/// K5: an unknown rule name is an error that points at the name.
#[test]
fn unknown_rule_names_are_errors() {
    expect("check master: bogus_rule(1)", "E0410", "bogus_rule");
    expect("check lead_trk: nonsense", "E0410", "nonsense");
    let src = format!("{BASE}check master: true_peek(< -1dBTP)\n");
    let errs = compile_source_str("checks.mz", &src).unwrap_err();
    assert!(
        errs[0].message.contains("`true_peak`"),
        "{}",
        errs[0].message
    );
    // One bad rule does not hide the next.
    assert_eq!(
        errors("check master: bogus_rule(1), another_bogus, lra(< 8LU)")
            .iter()
            .map(|(code, at)| (code.as_str(), at.as_str()))
            .collect::<Vec<_>>(),
        [("E0410", "bogus_rule"), ("E0410", "another_bogus")]
    );
}

/// K3/K4: wrong arity, argument names and shapes are errors; nothing is dropped
/// and nothing is defaulted.
#[test]
fn malformed_arguments_are_errors_not_defaults() {
    // Missing or surplus arguments.
    expect("check master: lra()", "E0411", "lra()");
    expect("check master: true_peak", "E0411", "true_peak");
    expect("check master: lufs", "E0411", "lufs");
    expect("check lead: range", "E0411", "range");
    expect(
        "check master: ltas(60Hz .. 200Hz)",
        "E0411",
        "ltas(60Hz .. 200Hz)",
    );
    expect(
        "check lead: range(C4..C6, D1..D2)",
        "E0411",
        "range(C4..C6, D1..D2)",
    );
    expect("check lead: overrun(3)", "E0411", "overrun(3)");
    expect(
        "check lead: monophonic(0, 1beats)",
        "E0411",
        "monophonic(0, 1beats)",
    );

    // Argument names. A misnamed bound is also a missing one.
    assert_eq!(
        errors("check master: true_peak(bogus_name = -20dBTP)")
            .iter()
            .map(|(code, at)| (code.as_str(), at.as_str()))
            .collect::<Vec<_>>(),
        [
            ("E0412", "bogus_name"),
            ("E0411", "true_peak(bogus_name = -20dBTP)")
        ]
    );
    expect("check lead: prosody(anything = 5s)", "E0412", "anything");
    expect("check lead: range(C4..C6, scope = full)", "E0412", "scope");
    assert_eq!(
        errors("check master: crest(min = 30dB, max = 2dB)")
            .iter()
            .map(|(code, at)| (code.as_str(), at.as_str()))
            .collect::<Vec<_>>(),
        [
            ("E0412", "min"),
            ("E0412", "max"),
            ("E0411", "crest(min = 30dB, max = 2dB)")
        ]
    );
    expect(
        "check lead: prosody(4s, max_phrase = 5s)",
        "E0413",
        "max_phrase = 5s",
    );

    // Values that are not numbers.
    expect("check master: lra(\"foo\")", "E0416", "\"foo\"");
    expect("check master: true_peak(< true)", "E0416", "true");
    expect("check lead: prosody(\"x\")", "E0416", "\"x\"");
    expect("check master: crest(> lead)", "E0416", "lead");
}

/// K4: a form the rule cannot read is an error, never a silently dropped rule.
#[test]
fn unsupported_comparator_forms_are_errors() {
    // A bare value says nothing about direction.
    expect("check master: lufs(-14LUFS)", "E0415", "-14LUFS");
    expect("check master: lra(8LU)", "E0415", "8LU");
    expect("check master: true_peak(-1dBTP)", "E0415", "-1dBTP");
    expect("check master: crest(8dB)", "E0415", "8dB");
    expect("check master: ms_ratio(5dB)", "E0415", "5dB");
    expect("check master: stem_null(-90dB)", "E0415", "-90dB");
    expect("check lead: range(C4)", "E0415", "C4");
    assert_eq!(
        errors("check master: ltas(1kHz, -12dB)")
            .iter()
            .map(|(code, at)| (code.as_str(), at.as_str()))
            .collect::<Vec<_>>(),
        [("E0415", "1kHz"), ("E0415", "-12dB")]
    );
    // A tolerance or a breath limit is one value, not a bound.
    expect("check lead: monophonic(> 1beats)", "E0415", "> 1beats");
    expect(
        "check lead: prosody(max_phrase = 2s .. 4s)",
        "E0415",
        "2s .. 4s",
    );
    // The sub band is everything below the cutoff.
    expect(
        "check master: sub_mono_corr(> 150Hz, > 0.95)",
        "E0415",
        "> 150Hz",
    );
    assert_eq!(
        errors("check master: sub_mono_corr(> 0.95, < 150Hz)")
            .iter()
            .map(|(code, _)| code.as_str())
            .collect::<Vec<_>>(),
        ["E0415", "E0414"]
    );
}

/// K3/N6: a value of another dimension, or another decibel unit, is an error.
#[test]
fn wrong_units_are_errors() {
    expect("check master: true_peak(< -20Hz)", "E0414", "-20Hz");
    expect("check master: lra(< 5s)", "E0414", "5s");
    // Each end of a window is checked.
    for (checks, ends) in [
        ("check master: lufs(-40Hz .. -30Hz)", ["-40Hz", "-30Hz"]),
        ("check master: crest(C4..C6)", ["C4", "C6"]),
        ("check lead: range(48Hz .. 96Hz)", ["48Hz", "96Hz"]),
    ] {
        assert_eq!(
            errors(checks),
            ends.map(|at| ("E0414".to_owned(), at.to_owned())),
            "{checks}"
        );
    }
    expect("check lead: prosody(2beats)", "E0414", "2beats");
    expect("check lead: monophonic(10ms)", "E0414", "10ms");
    expect(
        "check master: sub_mono_corr(< 150dB, > 0.9)",
        "E0414",
        "150dB",
    );
    // Decibel units are not interchangeable where the reference differs.
    expect("check master: lufs(-14dB .. -10dB)", "E0414", "14dB");
    expect("check master: lra(< 8LUFS)", "E0414", "8LUFS");
    expect("check master: crest(> 8LU)", "E0414", "8LU");
    expect("check master: true_peak(< -1LUFS)", "E0414", "1LUFS");
    // A bare number reads in the rule's own unit; plain dB is a peak or range unit.
    assert_eq!(
        rules("check master: true_peak(< -1dB), lra(< 8dB), crest(> 8), lufs(-14 .. -10)").len(),
        4
    );
    assert_eq!(
        rules("check lead: range(48 .. 72)"),
        [GateRule::PitchRange {
            bound: GateBound::window(48.0, 72.0),
        }]
    );
}

#[test]
fn ltas_allows_dc_but_requires_positive_bandwidth() {
    assert!(matches!(
        rules("check master: ltas(0Hz .. 120Hz, >= -10dB)").as_slice(),
        [GateRule::LtasBand {
            low_hz: 0.,
            high_hz: 120.,
            ..
        }]
    ));
    for band in [
        "-1Hz .. 120Hz",
        "0Hz .. 0Hz",
        "120Hz .. 120Hz",
        "120Hz .. 0Hz",
    ] {
        expect(
            &format!("check master: ltas({band}, >= -10dB)"),
            "E0418",
            band,
        );
    }
}

#[test]
fn bounds_that_cannot_hold_are_errors() {
    expect("check lead: range(C6..C4)", "E0418", "C6..C4");
    expect(
        "check master: lufs(-10LUFS .. -14LUFS)",
        "E0418",
        "-10LUFS .. -14LUFS",
    );
    expect(
        "check master: sub_mono_corr(< 150Hz, > 95)",
        "E0418",
        "> 95",
    );
    expect(
        "check master: sub_mono_corr(< 0Hz, > 0.9)",
        "E0418",
        "< 0Hz",
    );
    expect(
        "check master: ltas(200Hz .. 60Hz, < -6dB)",
        "E0418",
        "200Hz .. 60Hz",
    );
    expect("check lead: prosody(max_phrase = 0s)", "E0418", "0s");
}

/// K8: a target must exist, and a score rule needs a target that plays a part.
#[test]
fn unknown_and_partless_targets_are_errors() {
    expect("check mastre: true_peak(< -1dBTP)", "E0419", "mastre");
    expect("check lead_trck: range(C4..C6)", "E0419", "lead_trck");
    // Every rule of an unknown target is still validated.
    assert_eq!(
        errors("check typo_trk: lufs(< -5LUFS), range(C4), bogus(1)")
            .iter()
            .map(|(code, at)| (code.as_str(), at.as_str()))
            .collect::<Vec<_>>(),
        [("E0419", "typo_trk"), ("E0415", "C4"), ("E0410", "bogus")]
    );
    let src = format!("{BASE}check mix_buss: crest(> 6dB)\n");
    let errs = compile_source_str("checks.mz", &src).unwrap_err();
    assert!(errs[0].message.contains("`mix_bus`"), "{}", errs[0].message);

    expect("check master: range(C4..C6)", "E0420", "range(C4..C6)");
    expect("check mix_bus: monophonic", "E0420", "monophonic");

    // Part, track, bus and master are all targets for acoustic rules.
    for target in ["lead", "lead_trk", "mix_bus", "master"] {
        let lowered = rules(&format!("check {target}: true_peak(< -1dBTP)"));
        assert_eq!(lowered.len(), 1, "{target}");
    }
}

/// Friction: a loudness rule can be limited to the full piece or to sections.
#[test]
fn scope_qualifies_acoustic_rules() {
    let scope_of = |text: &str| {
        let lowered = rules(&format!("check master: lufs(-14LUFS .. -10LUFS{text})"));
        lowered[0].scope().cloned().unwrap()
    };
    assert_eq!(scope_of(""), GateScope::Any);
    assert_eq!(scope_of(", scope = any"), GateScope::Any);
    assert_eq!(scope_of(", scope = full"), GateScope::Full);
    assert_eq!(scope_of(", scope = section"), GateScope::Section);
    assert_eq!(
        scope_of(", scope = \"b\""),
        GateScope::NamedSection("b".into())
    );
    assert_eq!(
        scope_of(", scope = \"a#1\""),
        GateScope::NamedSection("a#1".into())
    );
    assert_eq!(
        rules("check lead_trk: true_peak(< -3dBTP, scope = section), crest(scope = full, > 6dB)"),
        [
            GateRule::TruePeak {
                bound: ceiling(-3.0),
                scope: GateScope::Section,
            },
            GateRule::CrestFactor {
                bound: floor(6.0),
                scope: GateScope::Full,
            },
        ]
    );

    expect(
        "check master: lra(< 8LU, scope = sometimes)",
        "E0421",
        "sometimes",
    );
    expect("check master: lra(< 8LU, scope = 3)", "E0421", "3");
    expect(
        "check master: lra(< 8LU, scope = \"bridge\")",
        "E0421",
        "\"bridge\"",
    );
    expect(
        "check master: lra(< 8LU, scope = \"a#3\")",
        "E0421",
        "\"a#3\"",
    );
    expect(
        "check master: lra(< 8LU, scope = full, scope = section)",
        "E0413",
        "scope = section",
    );
}

#[test]
fn rules_and_declarations_carry_their_source_location() {
    let checks = "check master: lra(< 8LU), true_peak(< -1dBTP)";
    let src = format!("{BASE}{checks}\n");
    let ws = compile_source_str("checks.mz", &src).unwrap();
    let decl = &ws.topology.gates[0];
    let text = |span: muz_types::ByteSpan| &src[span.start as usize..span.end as usize];
    let location = decl.location.as_ref().unwrap();
    assert_eq!(location.file, "checks.mz");
    assert_eq!(text(location.span).trim_end(), checks);
    assert_eq!(decl.rule_locations.len(), decl.rules.len());
    assert_eq!(text(decl.rule_locations[0].span), "lra(< 8LU)");
    assert_eq!(
        text(decl.rule_location(1).unwrap().span),
        "true_peak(< -1dBTP)"
    );
}

/// K1: a bare comparator is a bound, never a value.
#[test]
fn a_bare_comparator_is_not_a_value() {
    let errs = compile("let x = > 5\ncheck x == 5").unwrap_err();
    assert!(
        errs.iter().any(|d| d.message.contains("comparator")),
        "{errs:#?}"
    );
}

/// K9: a false assertion compiles; it is recorded with its operands and location.
#[test]
fn a_false_assertion_is_recorded_not_raised() {
    let checks = "let a = 3\nlet b = 5\ncheck a + 1 > b\ncheck a < b, \"a below b\"\n\
                  check a + 2 == b\ncheck [a, b] == [3, 4], \"lists differ\"\ncheck false";
    let src = format!("{BASE}{checks}\n");
    let ws =
        compile_source_str("checks.mz", &src).expect("a false assertion is not a compile error");
    let found = &ws.check_assertions;
    assert_eq!(
        found.iter().map(|a| a.passed).collect::<Vec<_>>(),
        [false, true, true, false, false]
    );

    let first = &found[0];
    assert_eq!(first.file, "checks.mz");
    assert_eq!(
        &src[first.span.start as usize..first.span.end as usize].trim_end(),
        &"check a + 1 > b"
    );
    assert_eq!(first.line as usize, BASE.lines().count() + 3);
    assert_eq!(first.message, None);
    let comparison = first.comparison.as_ref().unwrap();
    assert_eq!(
        (
            comparison.op,
            comparison.lhs.as_str(),
            comparison.rhs.as_str()
        ),
        (GateCompareOp::Gt, "4", "5")
    );
    assert_eq!(first.operands, Some((4.0, 5.0)));

    // A passing assertion carries no operands.
    assert_eq!(found[1].message.as_deref(), Some("a below b"));
    assert_eq!((&found[1].comparison, found[1].operands), (&None, None));

    let lists = &found[3];
    assert_eq!(lists.message.as_deref(), Some("lists differ"));
    let comparison = lists.comparison.as_ref().unwrap();
    assert_eq!(
        (
            comparison.op,
            comparison.lhs.as_str(),
            comparison.rhs.as_str()
        ),
        (GateCompareOp::Eq, "[3, 5]", "[3, 4]")
    );
    assert_eq!(lists.operands, None);

    // Not a comparison: nothing to show beyond the failure itself.
    assert_eq!((&found[4].comparison, found[4].operands), (&None, None));
}

#[test]
fn failed_comparisons_show_values_in_their_written_units() {
    let ws = compile("check span(lead) == 3beats\ncheck 250ms > 1s").unwrap();
    let span = ws.check_assertions[0].comparison.as_ref().unwrap();
    assert_eq!((span.lhs.as_str(), span.rhs.as_str()), ("8beats", "3beats"));
    assert_eq!(ws.check_assertions[0].operands, Some((8.0, 3.0)));
    let time = ws.check_assertions[1].comparison.as_ref().unwrap();
    assert_eq!((time.lhs.as_str(), time.rhs.as_str()), ("0.25s", "1s"));
}

/// The shipped examples declare checks; strict lowering must accept all of them.
#[test]
fn shipped_examples_declare_only_valid_checks() {
    let examples = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples");
    let mut declared = 0;
    for name in [
        "centrifuge_band.mz",
        "chamber_miniature.mz",
        "midnight_arpeggio.mz",
        "polyrhythm_etude",
    ] {
        match muz_score::compile_target(&examples.join(name)) {
            Ok(ws) => {
                declared += ws
                    .topology
                    .gates
                    .iter()
                    .map(|g| g.rules.len())
                    .sum::<usize>();
                assert!(ws.check_assertions.iter().all(|a| a.passed), "{name}");
            }
            // An example may fail to compile for reasons outside its checks.
            Err(errs) => {
                let check_errors: Vec<_> = errs
                    .iter()
                    .filter(|d| d.code == "E0401" || ("E0410"..="E0423").contains(&d.code.as_str()))
                    .collect();
                assert!(check_errors.is_empty(), "{name}: {check_errors:#?}");
            }
        }
    }
    assert!(
        declared > 0,
        "no example compiled far enough to lower a check"
    );
}

/// N2: an assertion must be a boolean; truthiness let misspellings pass.
#[test]
fn an_assertion_that_is_not_a_boolean_is_an_error() {
    expect("check 5", "E0422", "check 5");
    expect("check \"no\"", "E0422", "check \"no\"");
    // An undefined name is either not a boolean or an evaluation error,
    // depending on whether the evaluator rejects unbound names itself.
    let (code, at) = error("check undefined_name, \"undefined name\"");
    assert!(
        ["E0422", "E0401", "E0320"].contains(&code.as_str()),
        "{code}"
    );
    assert_eq!(at, "check undefined_name, \"undefined name\"");
    expect("check [1, 2]", "E0422", "check [1, 2]");
    expect("check 1 + 1", "E0422", "check 1 + 1");
    assert!(compile("check true\ncheck 1 < 2\ncheck !(1 > 2)").is_ok());
}
