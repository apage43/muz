//! Composer friction reports retired by the boundary checks: zone tables,
//! direction words, empty automation curves and automation targets.
#![allow(non_snake_case)]

mod S_eval_common;

use S_eval_common::*;
use muz_score::eval::{EvalErrorKind, Value};
use muz_score::perf_meta::PerformModifier;
use muz_types::StrumDirection;

#[test]
fn a_zone_without_a_path_is_an_error_naming_its_index() {
    let src = "let z = sampler.zones([{ path: \"a.wav\", root_midi: 60 }, { root_midi: 62 }])";
    let error = failure(src);
    assert_eq!(error.kind, EvalErrorKind::ZoneWithoutPath { index: 1 });
    assert_eq!(error.code().map(|c| c.as_str()), Some("E0352"));
    // A derived table whose lookup came back empty or null.
    assert_eq!(
        code("let z = sampler.zones([{ path: \"\", root_midi: 60 }])"),
        "E0352"
    );
    assert_eq!(
        code("let z = sampler.zones([{ path: null, root_midi: 60 }])"),
        "E0352"
    );
    // A misspelled zone field, an entry that is not a zone and a path that is
    // not text are errors too.
    let EvalErrorKind::UnknownArgument { name, .. } =
        kind("let z = sampler.zones([{ path: \"a.wav\", roots: 60 }])")
    else {
        panic!("expected an unknown zone field");
    };
    assert_eq!(name, "roots");
    assert_eq!(
        code("let z = sampler.zones([{ path: \"a.wav\" }, 3])"),
        "E0327"
    );
    assert_eq!(code("let z = sampler.zones([{ path: 3 }])"), "E0327");
    // The compiler reports it for a track too.
    let errors = compile_errors(&format!(
        "{PART}track t = p -> sampler.zones([{{ path: \"a.wav\" }}, {{ root_midi: 62 }}]) -> master\n"
    ));
    assert!(messages(&errors).contains("E0352"), "{}", messages(&errors));
    match value("let z = sampler.zones([{ path: \"a.wav\", root_midi: 60, lokey: 60, hikey: 64 }])")
    {
        Value::Device(d) => assert_eq!(d.extra.as_ref().map(|e| e.zones.len()), Some(1)),
        other => panic!("{other:?}"),
    }
}

#[test]
fn strum_direction_words_ignore_functions_named_up_and_down() {
    // The reported shape: a module with its own `up` and `down` functions
    // and a strum step held in a variable, applied with `.with`.
    let src = "fn up(x) = x + 12\nfn down(x) = x - 12\nfn stroke(p, step) = p.with(strum(up step))\n\
               let p = stroke(chord([c4, e4, g4], 1beats), 9ms)";
    let Value::Pattern(p) = value(src) else {
        panic!("pattern expected");
    };
    match p.modifiers.as_slice() {
        [PerformModifier::Strum { direction, step_s }] => {
            assert_eq!(*direction, StrumDirection::Up);
            assert!((step_s - 0.009).abs() < 1e-12);
        }
        other => panic!("{other:?}"),
    }
}

fn drive_piece(automate: &str) -> String {
    format!(
        "{PART}track t = p -> synth.studio() -> [fx.drive(id = \"dr\", drive_db = 17.5dB), fx(\"fx.gain\", {{ id: \"g\" }})] -> master\n{automate}\n"
    )
}

#[test]
fn an_empty_generated_curve_is_an_error() {
    let errors = compile_errors(&drive_piece(
        "fn points(n) = filter([[0, -90], [4, 0]], fn(pt) => n > 0)\nautomate t.g.gain_db = curve(points(0))",
    ));
    assert_eq!(errors[0].code, "E0339", "{}", messages(&errors));
}

#[test]
fn drive_can_be_automated_in_db_as_it_is_declared() {
    let ws = compile_ok(&drive_piece(
        "automate t.dr.drive_db in a: 0dB -> 20dB linear",
    ));
    let seg = &ws.topology.automations[0];
    assert!((seg.from_value - 1.0).abs() < 1e-5, "{seg:?}");
    assert!((seg.to_value - 10.0).abs() < 1e-4, "{seg:?}");
    let ws = compile_ok(&drive_piece(
        "automate t.dr.drive_db = curve([[0, 0], [4, 20]])",
    ));
    let ys: Vec<f32> = ws.topology.automations[0]
        .waypoints
        .iter()
        .map(|w| w.1)
        .collect();
    assert!(
        (ys[0] - 1.0).abs() < 1e-5 && (ys[1] - 10.0).abs() < 1e-4,
        "{ys:?}"
    );
    // The linear parameter keeps its own scale.
    let ws = compile_ok(&drive_piece("automate t.dr.drive in a: 2 -> 4 linear"));
    assert_eq!(ws.topology.automations[0].to_value, 4.0);
    // A dB alias rejects a value that is not a level.
    let errors = compile_errors(&drive_piece(
        "automate t.dr.drive_db in a: 10% -> 50% linear",
    ));
    assert!(messages(&errors).contains("E0346"), "{}", messages(&errors));
}

#[test]
fn automation_endpoints_are_read_in_the_parameter_unit() {
    let piece = |automate: &str| {
        format!(
            "{PART}track t = p -> synth.studio() -> [comp(id = \"c\"), hp(id = \"h\")] -> master\n{automate}\n"
        )
    };
    // `5ms` on an `_ms` parameter is 5, not 0.005.
    let ws = compile_ok(&piece("automate t.c.attack_ms in a: 5ms -> 20ms linear"));
    let seg = &ws.topology.automations[0];
    assert_eq!((seg.from_value, seg.to_value), (5.0, 20.0));
    let errors = compile_errors(&piece("automate t.h.cutoff_hz in a: -6dB -> 0dB linear"));
    assert!(messages(&errors).contains("E0346"), "{}", messages(&errors));
}

#[test]
fn a_device_inside_a_rack_is_an_automation_target() {
    let ws = compile_ok(&format!(
        "{PART}track t = p -> synth.studio() -> [rack([[lp(400Hz)], [fx.drive(id = \"hi_drive\")]])] -> master\n\
         automate t.hi_drive.drive in a: 2 -> 4 linear\n"
    ));
    let rack = ws
        .topology
        .devices
        .iter()
        .find(|d| d.spec.type_id == "fx.rack")
        .unwrap();
    let seg = &ws.topology.automations[0];
    assert_eq!(seg.target_node, rack.node_id);
    let spec = rack.extra.as_ref().unwrap().rack.as_ref().unwrap();
    assert_eq!(
        spec.locate_inner_param(seg.param),
        Some((1, 0, muz_types::ParamIdx(0)))
    );
}
