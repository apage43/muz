//! Automation target validation reads `ParamSpec::automatable`: a parameter
//! fixed when its device is built cannot be automated or modulated.
#![allow(non_snake_case)]

mod S_eval_common;

use S_eval_common::*;
use muz_score::eval::EvalErrorKind;

fn drive_piece(automate: &str) -> String {
    format!(
        "{PART}track t = p -> synth.studio() -> [fx.drive(id = \"dr\")] -> master\n{automate}\n"
    )
}

#[test]
fn automating_a_fixed_parameter_is_an_error_at_the_target() {
    let body = drive_piece("automate t.dr.oversample in a: 1 -> 4 linear");
    let src = format!("{HEAD}{body}");
    let errors = compile_errors(&body);
    let d = errors
        .iter()
        .find(|d| d.code == "E0244")
        .unwrap_or_else(|| panic!("{}", messages(&errors)));
    assert!(d.message.contains("`oversample`"), "{d:?}");
    assert_eq!(
        &src[d.span.start as usize..d.span.end as usize],
        "t.dr.oversample"
    );
    // A curve too.
    let errors = compile_errors(&drive_piece(
        "automate t.dr.oversample = curve([[0, 1], [4, 2]])",
    ));
    assert!(messages(&errors).contains("E0244"), "{}", messages(&errors));
    // An automatable parameter of the same device still works.
    let ws = compile_ok(&drive_piece("automate t.dr.drive in a: 2 -> 4 linear"));
    assert_eq!(ws.topology.automations.len(), 1);
}

#[test]
fn a_sampler_release_override_cannot_be_automated() {
    let errors = compile_errors(&format!(
        "{PART}track t = p -> sampler.sfz(\"x.sfz\", release_s = 0.3) -> master\nautomate t.release_s in a: 0.1 -> 0.5 linear\n"
    ));
    assert!(messages(&errors).contains("E0244"), "{}", messages(&errors));
}

#[test]
fn a_rack_modulation_cannot_target_a_fixed_parameter() {
    let EvalErrorKind::ParameterValue { name, valid, .. } = kind(
        "let r = rack([[fx.drive()]], mods = [{ source: \"lfo_sine\", target: \"0.0.oversample\" }])",
    ) else {
        panic!("expected a bad target");
    };
    assert_eq!(name, "target");
    assert!(valid.contains(&"0.0.drive".to_owned()), "{valid:?}");
    assert!(!valid.contains(&"0.0.oversample".to_owned()), "{valid:?}");
}
