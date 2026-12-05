//! Type annotations on `let` bindings and function parameters are enforced
//! when the value is known, including the device roles `Instrument` and `Fx`,
//! and a track's instrument and inserts must play the role their position
//! needs.
#![allow(non_snake_case)]

mod S_eval_common;

use S_eval_common::*;
use muz_score::eval::EvalErrorKind;

#[test]
fn role_annotations_are_enforced() {
    let EvalErrorKind::AnnotationMismatch {
        name,
        expected,
        found,
    } = kind("let x: Instrument = fx.reverb()")
    else {
        panic!("expected an annotation mismatch");
    };
    assert_eq!((name.as_str(), expected.as_str()), ("x", "Instrument"));
    assert!(
        found.contains("fx.reverb") && found.contains("effect"),
        "{found}"
    );
    assert_eq!(code("let x: Fx = synth.studio()"), "E0350");
    assert_eq!(code("let x: Instrument = 5"), "E0350");
    assert_eq!(code("let x: Device = [1, 2]"), "E0350");
    // Matching roles pass, and so does `null`.
    value("let x: Instrument = synth.studio()");
    value("let x: Fx = fx.reverb()");
    value("let x: Device = fx.reverb()");
    value("let x: Instrument = null");
}

#[test]
fn value_and_dimension_annotations_are_enforced_at_run_time() {
    // A function result has no static type, so only evaluation can see it.
    assert_eq!(code("fn f() = 3s\nlet x: Freq = f()"), "E0350");
    assert_eq!(code("fn f() = 3\nlet x: Pattern = f()"), "E0350");
    assert_eq!(code("fn f() = 2beats\nlet x: Int = f()"), "E0350");
    assert_eq!(code("fn f() = 2.5\nlet x: Int = f()"), "E0350");
    assert_eq!(code("fn f() = \"a\"\nlet x: Bool = f()"), "E0350");
    // A plain number is read in the annotated unit, as at device parameters.
    value("fn f() = 440\nlet x: Freq = f()");
    value("fn f() = 50%\nlet x: Ratio = f()");
    value("fn f() = 0.5\nlet x: Float = f()");
}

#[test]
fn function_parameter_annotations_are_enforced_at_the_call() {
    let error = failure("fn f(cutoff: Freq) = cutoff\nlet x = f(3s)");
    let EvalErrorKind::AnnotationMismatch { name, expected, .. } = &error.kind else {
        panic!("expected an annotation mismatch, got {:?}", error.kind);
    };
    assert_eq!((name.as_str(), expected.as_str()), ("cutoff", "Freq"));
    assert_eq!(code("fn f(p: Pattern) = p\nlet x = f(3)"), "E0350");
    assert_eq!(
        code("fn f(fx: Fx) = fx\nlet x = f(synth.studio())"),
        "E0350"
    );
    assert_eq!(code("fn f(t: Time) = t\nlet x = f(1beats)"), "E0350");
    value("fn f(cutoff: Freq) = cutoff\nlet x = f(440Hz)");
    value("fn f(cutoff: Freq) = cutoff\nlet x = f(440)");
    value("fn f(fx: Fx = null) = fx\nlet x = f()");
}

#[test]
fn block_let_annotations_are_enforced() {
    let src = "fn f(t) {\n  let level: Db = t\n  level\n}\nlet x = f(3s)";
    let error = failure(src);
    assert_eq!(error.code().map(|c| c.as_str()), Some("E0350"));
    let span = error.span.expect("span");
    assert_eq!(&src[span.start as usize..span.end as usize], "t");
    value("fn f(t) {\n  let level: Db = t\n  level\n}\nlet x = f(-3dB)");
}

#[test]
fn top_level_let_annotations_are_enforced_by_the_compiler() {
    let errors = compile_errors(&format!(
        "fn f() = fx.reverb()\nlet inst: Instrument = f()\n{PART}"
    ));
    assert!(
        messages(&errors).contains("`inst` is declared `Instrument`"),
        "{}",
        messages(&errors)
    );
}

#[test]
fn unknown_type_names_fail_compilation() {
    let errors = compile_errors(&format!("let x: Bogus = 5\n{PART}"));
    assert!(
        errors.iter().any(|d| d.code == "E0250"),
        "{}",
        messages(&errors)
    );
}

#[test]
fn a_track_instrument_must_be_an_instrument_and_inserts_effects() {
    let errors = compile_errors(&format!("{PART}track t = p -> fx.reverb() -> master\n"));
    let text = messages(&errors);
    assert!(
        text.contains("E0351") && text.contains("fx.reverb"),
        "{text}"
    );

    let errors = compile_errors(&format!(
        "{PART}track t = p -> synth.studio() -> [hp(40Hz), synth.studio()] -> master\n"
    ));
    let text = messages(&errors);
    assert!(
        text.contains("E0351") && text.contains("synth.studio"),
        "{text}"
    );

    let fx_patch = "patch warm(drive: Ratio = 20%) : Fx {\n  out stereo(audio.in_l * drive, audio.in_r * drive)\n}\n";
    let errors = compile_errors(&format!(
        "{fx_patch}{PART}track t = p -> warm() -> master\n"
    ));
    assert!(messages(&errors).contains("E0351"), "{}", messages(&errors));

    compile_ok(&format!(
        "{fx_patch}{PART}track t = p -> synth.studio() -> [warm(), hp(40Hz)] -> master\n"
    ));
}
