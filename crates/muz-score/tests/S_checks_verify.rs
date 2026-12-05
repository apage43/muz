//! Variations on the check-rule defects that the lowering tests do not cover:
//! bounds held in names, misspelled assertion calls, multi-file pieces, and
//! comparators written where no bound is read.
#![allow(non_snake_case)]

use muz_score::{compile_source_str, compile_target};
use muz_types::{DiagnosticSeverity, GateBound, GateRule, GateScope};

const BASE: &str = "piece verify
meter 4/4
tempo 120bpm
key C major
form a:2 b:1

part lead in a : Poly {
  score {
    | c4:q e4:q g4:q c5:q | d4:h b4:h |
  }
}
part echo in a : Poly {
  score {
    | c4:q e4:q g4:q c5:q | d4:h b4:h |
  }
}

track lead_trk = lead -> synth.studio() -> mix_bus @ -6.0dB
bus mix_bus = [fx.hp()] -> master @ -1.0dB
";

fn codes(checks: &str) -> Vec<String> {
    let src = format!("{BASE}{checks}\n");
    match compile_source_str("verify.mz", &src) {
        Ok(_) => panic!("`{checks}` compiled"),
        Err(errs) => errs
            .iter()
            .filter(|d| d.severity == DiagnosticSeverity::Error)
            .map(|d| d.code.to_string())
            .collect(),
    }
}

/// K1 variation: the comparator is read from the syntax even when its value is
/// a name, and a comparator never travels through a binding.
#[test]
fn a_comparator_on_a_named_value_keeps_its_direction() {
    let src = format!(
        "{BASE}let peak_limit = -1.5dBTP\nlet crest_floor = 6dB\n\
         check master: true_peak(< peak_limit), crest(>= crest_floor)\n"
    );
    let ws = compile_source_str("verify.mz", &src).unwrap();
    assert_eq!(
        ws.topology.gates[0].rules,
        [
            GateRule::TruePeak {
                bound: GateBound::Ceiling {
                    max: -1.5,
                    inclusive: false
                },
                scope: GateScope::Any,
            },
            GateRule::CrestFactor {
                bound: GateBound::at_least(6.0),
                scope: GateScope::Any,
            },
        ]
    );
    // A comparator bound to a name is an error at the binding, not a value.
    assert!(!codes("let limit = < -1dBTP\ncheck master: true_peak(limit)").is_empty());
    // A comparator in a function argument or list is not a value either.
    assert!(!codes("let xs = [< 3, 4]\ncheck len(xs) == 2").is_empty());
}

/// K1 variation: a comparator whose operand is itself a window has no single limit.
#[test]
fn a_comparator_on_a_window_is_an_error() {
    // Rejected by the parser or by lowering; either way it is not a rule.
    assert!(!codes("check master: lufs(< -14LUFS .. -10LUFS)").is_empty());
    assert!(!codes("check master: lufs(< (-14LUFS .. -10LUFS))").is_empty());
}

/// N2 variation: a misspelled helper call in an assertion cannot pass.
#[test]
fn a_misspelled_call_in_an_assertion_is_an_error() {
    let found = codes("check disjont(lead, echo)");
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        ["E0422", "E0401", "E0321"].contains(&found[0].as_str()),
        "{found:?}"
    );
    // The correctly spelled call is a boolean and simply fails.
    let src = format!("{BASE}check disjoint(lead, echo)\n");
    let ws = compile_source_str("verify.mz", &src).unwrap();
    assert_eq!(ws.check_assertions.len(), 1);
    assert!(!ws.check_assertions[0].passed);
}

/// K9 variation: a false assertion does not block compilation even when other
/// assertions pass, and a failing assertion in one file of a multi-file piece
/// carries that file and its own line.
#[test]
fn assertions_in_a_multi_file_piece_carry_their_own_file_and_line() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("spine.mz"),
        "piece multi\nmeter 4/4\ntempo 120bpm\nkey C major\nform a:1\n\
         bus mix_bus = [fx.hp()] -> master @ -1.0dB\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("lead.mz"),
        "part lead in a : Poly {\n  score {\n    | c4:q e4:q g4:q c5:q |\n  }\n}\n\
         track lead_trk = lead -> synth.studio() -> mix_bus\n\
         check 1 < 2\n\
         check span(lead) == 3beats, \"one bar\"\n\
         check lead_trk: range(C4..C5), true_peak(< -1dBTP)\n\
         check mix_bus: crest(> 3dB)\n",
    )
    .unwrap();
    let ws = compile_target(dir.path()).unwrap_or_else(|e| panic!("{e:#?}"));
    let failed: Vec<_> = ws.check_assertions.iter().filter(|a| !a.passed).collect();
    assert_eq!(failed.len(), 1);
    let a = failed[0];
    assert!(a.file.ends_with("lead.mz"), "{}", a.file);
    assert_eq!(a.line, 8);
    assert_eq!(a.message.as_deref(), Some("one bar"));
    assert_eq!(a.operands, Some((4.0, 3.0)));
    // Targets declared in another file of the piece resolve.
    assert_eq!(ws.topology.gates.len(), 2);
    let decl = ws
        .topology
        .gates
        .iter()
        .find(|g| g.target == "lead_trk")
        .unwrap();
    assert!(decl.location.as_ref().unwrap().file.ends_with("lead.mz"));
}

/// K8 variation: a bus that exists only because a track sends to it is a bus
/// target like any declared one, not an unknown name. (An output must name a
/// declared bus.)
#[test]
fn implicit_buses_are_check_targets() {
    let src = "piece implicit\nmeter 4/4\ntempo 120bpm\nkey C major\nform a:1\n\
               part lead in a : Poly {\n  score {\n    | c4:q e4:q g4:q c5:q |\n  }\n}\n\
               track lead_trk = lead -> synth.studio() -> master @ -3dB, sends = { band_bus: -6dB, verb_aux: -12dB }\n\
               check band_bus: crest(> 3dB)\n\
               check verb_aux: true_peak(< -1dBTP)\n";
    let ws = compile_source_str("implicit.mz", src).unwrap_or_else(|e| panic!("{e:#?}"));
    assert_eq!(ws.topology.gates.len(), 2);
    for id in ["band_bus", "verb_aux"] {
        assert!(ws.topology.buses.iter().any(|b| b.bus_id == id), "{id}");
    }
    // A score rule on an implicit bus is still a score rule without a part.
    let src = src.replace("crest(> 3dB)", "range(C4..C5)");
    let errs = compile_source_str("implicit.mz", &src).unwrap_err();
    assert_eq!(
        errs.iter().map(|d| d.code.as_str()).collect::<Vec<_>>(),
        ["E0420"]
    );
}

/// K8 variation: a misspelled `master` is suggested as `master`.
#[test]
fn a_misspelled_master_suggests_master() {
    let src = format!("{BASE}check mastre: true_peak(< -1dBTP)\n");
    let errs = compile_source_str("verify.mz", &src).unwrap_err();
    assert_eq!(errs.len(), 1);
    assert_eq!(errs[0].code, "E0419");
    assert!(errs[0].message.contains("`master`"), "{}", errs[0].message);
}

/// K3 variation: arguments beyond those a rule reads are errors even when
/// every one of them is well formed.
#[test]
fn surplus_well_formed_arguments_are_errors() {
    assert_eq!(codes("check master: lra(> 6LU, < 10LU)"), ["E0411"]);
    assert_eq!(
        codes("check master: ltas(60Hz .. 200Hz, < -6dB, > -30dB)"),
        ["E0411"]
    );
    assert_eq!(codes("check lead: zone_coverage(1)"), ["E0411"]);
}
