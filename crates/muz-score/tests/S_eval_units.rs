//! Units and enumerations are checked where a value reaches the engine:
//! device parameters, patch constructor arguments and faders. A number of the
//! wrong dimension, an unknown mode name and an index outside an enumeration
//! are errors, never a raw magnitude.
#![allow(non_snake_case)]

mod S_eval_common;

use S_eval_common::*;
use muz_score::eval::EvalErrorKind;

#[test]
fn device_parameters_reject_values_of_another_dimension() {
    for src in [
        "let d = fx(\"fx.hp\", { cutoff_hz: 3s })",
        "let d = hp(3s)",
        "let d = hp(-6dB)",
        "let d = fx(\"fx.gain\", { gain_db: 50% })",
        "let d = gain(200Hz)",
        "let d = fx(\"fx.gain\", { gain_db: 2beats })",
        "let d = fx.comp(attack = 2beats)",
        "let d = bus.stereo(pan = 200Hz)",
        "let d = reverb(mix = 3dB)",
        "let d = fx.pitch_shift(semitones = 3Hz)",
        "let d = synth.studio(cutoff = 3s)",
    ] {
        assert_eq!(code(src), "E0346", "{src}");
    }
    let EvalErrorKind::ArgumentUnit {
        callee,
        name,
        found,
        ..
    } = kind("let d = fx(\"fx.gain\", { gain_db: 2beats })")
    else {
        panic!("expected a unit error");
    };
    assert_eq!(
        (callee.as_str(), name.as_str(), found),
        ("fx.gain", "gain_db", "score time")
    );
}

#[test]
fn device_parameters_read_units_and_plain_numbers_in_their_native_unit() {
    assert_eq!(param("let d = hp(90Hz)", "cutoff_hz"), 90.0);
    assert_eq!(param("let d = hp(1.5kHz)", "cutoff_hz"), 1500.0);
    assert_eq!(param("let d = hp(90)", "cutoff_hz"), 90.0);
    assert_eq!(param("let d = comp(attack = 6ms)", "attack_ms"), 6.0);
    assert_eq!(param("let d = comp(attack = 6)", "attack_ms"), 6.0);
    assert_eq!(param("let d = comp(attack = 0.5s)", "attack_ms"), 500.0);
    assert_eq!(param("let d = gain(-6dB)", "gain_db"), -6.0);
    assert_eq!(param("let d = reverb(mix = 50%)", "mix"), 0.5);
    assert_eq!(param("let d = fx.pitch_shift(cents = 25c)", "cents"), 25.0);
    assert_eq!(
        param("let d = fx.pitch_shift(cents = 0.5st)", "cents"),
        50.0
    );
    assert_eq!(
        param("let d = fx.pitch_shift(semitones = 3st)", "semitones"),
        3.0
    );
    assert_eq!(param("let d = fx.stage(rt60_s = 1500ms)", "rt60_s"), 1.5);
    // The morph filter's drive is a gain in dB, also under its `drive_db` alias.
    assert_eq!(
        param("let d = fx.morph_filter(drive_db = 8dB)", "drive"),
        8.0
    );
    assert_eq!(code("let d = fx.morph_filter(drive = 50%)"), "E0346");
    // A tempo-synced delay stores a beat count, including after a wrapper edit.
    assert_eq!(param("let d = fx.delay(time = 0.5beats)", "time_s"), 0.5);
    assert_eq!(
        param("let d = fx.delay(1beats).with(time = 500ms)", "time_s"),
        0.5
    );
    assert_eq!(
        param("let d = fx.delay(0.5s).with(time = 1beats)", "time_s"),
        1.0
    );
    assert_eq!(code("let d = fx.delay(time = 200Hz)"), "E0346");
}

#[test]
fn device_options_outside_the_catalogue_are_unit_checked() {
    assert_eq!(code("let d = fx.reverb(decay = 2beats)"), "E0346");
    assert_eq!(code("let d = fx.reverb(damping_hz = 3s)"), "E0346");
    assert_eq!(code("let d = fx.drive(drive_db = 50%)"), "E0346");
    assert_eq!(
        code("let d = sampler.zones([], { release_ms: 1beats })"),
        "E0346"
    );
    let drive = param("let d = fx.drive(drive_db = 20dB)", "drive");
    assert!((drive - 10.0).abs() < 1e-4, "{drive}");
    assert_eq!(
        param(
            "let d = sampler.zones([], { release_ms: 120 })",
            "release_s"
        ),
        0.12
    );
    assert_eq!(
        param(
            "let d = sampler.zones([], { release_ms: 0.2s })",
            "release_s"
        ),
        0.2
    );
}

#[test]
fn the_studio_synth_reads_its_first_argument_by_unit_not_magnitude() {
    // A bare 30 used to become a 30 Hz cutoff because it was above 24; it is
    // a gain, and one above the +24 dB the synth allows.
    assert_eq!(param("let d = synth.studio(20)", "gain_db"), 20.0);
    assert_eq!(param("let d = synth.studio(20)", "cutoff_hz"), 3200.0);
    assert_eq!(code("let d = synth.studio(30)"), "E0347");
    assert_eq!(param("let d = synth.studio(-6dB)", "gain_db"), -6.0);
    assert_eq!(param("let d = synth.studio(800Hz)", "cutoff_hz"), 800.0);
    assert_eq!(param("let d = synth.studio(800Hz)", "gain_db"), -12.0);
    assert_eq!(code("let d = synth.studio(2s)"), "E0346");
}

#[test]
fn enumerated_parameters_take_their_own_names_and_indices() {
    assert_eq!(param("let d = fx.eq(mode = \"low_shelf\")", "mode"), 1.0);
    assert_eq!(param("let d = fx.eq(mode = \"Notch\")", "mode"), 3.0);
    assert_eq!(param("let d = fx.eq(mode = 2)", "mode"), 2.0);
    // The drive shapes follow the kernel: 1 is the asymmetric tube curve and
    // 2 the hard clip (the old shared table had them swapped).
    assert_eq!(param("let d = fx.drive(mode = \"tube\")", "mode"), 1.0);
    assert_eq!(param("let d = fx.drive(mode = \"hard\")", "mode"), 2.0);
    assert_eq!(
        param("let d = fx.envelope_filter(mode = \"bandpass\")", "mode"),
        2.0
    );
    assert_eq!(
        param(
            "let d = fx.morph_filter(preset = \"band_sculpt\")",
            "preset"
        ),
        5.0
    );
    assert_eq!(
        param("let d = synth.studio(waveform = \"sine\")", "waveform"),
        2.0
    );
    assert_eq!(param("let d = fx.gain(invert = true)", "invert"), 1.0);

    // A name of another parameter or device, a name nothing has, and an index
    // outside the enumeration are errors that list the valid values.
    for src in [
        "let d = fx(\"fx.eq\", { frequency_hz: 2kHz, gain_db: 3dB, q: 1.0, mode: \"highpass\" })",
        "let d = fx.eq(mode = \"shelf\")",
        "let d = fx.eq(mode = 7)",
        "let d = fx.eq(mode = 1.5)",
        "let d = fx.dynamic_eq(mode = \"notch\")",
        "let d = fx.drive(mode = \"bell\")",
        "let d = fx.morph_filter(preset = \"nope\")",
        "let d = fx.gain(invert = 0.5)",
    ] {
        assert_eq!(code(src), "E0348", "{src}");
    }
    let EvalErrorKind::ParameterValue { found, valid, .. } =
        kind("let d = fx.eq(mode = \"shelf\")")
    else {
        panic!("expected a parameter value error");
    };
    assert_eq!(found, "\"shelf\"");
    assert!(
        valid.iter().any(|v| v.starts_with("low_shelf")),
        "{valid:?}"
    );

    // A string where a number is expected is a type error, not 3.
    let EvalErrorKind::ArgumentType { name, .. } =
        kind("let d = fx(\"fx.hp\", { cutoff_hz: \"notch\", q: \"fuzz\" })")
    else {
        panic!("expected a type error");
    };
    assert_eq!(name, "cutoff_hz");
}

#[test]
fn patch_constructor_arguments_are_checked_against_the_declared_types() {
    let patch = "patch pad(cutoff: Freq = 640Hz, decay: Time = 1s, drive: Ratio = 28%, level: Db = -6dB) : Instrument {\n  \
                 node o = osc.saw(note.freq)\n  node f = filter.svf_lp(o, cutoff)\n  out stereo(f * drive)\n}\n";
    for (call, wrong) in [
        ("pad(cutoff = 3s)", "cutoff"),
        ("pad(cutoff = -6dB)", "cutoff"),
        ("pad(decay = 2beats)", "decay"),
        ("pad(decay = 200Hz)", "decay"),
        ("pad(level = 50%)", "level"),
        ("pad(drive = 3dB)", "drive"),
        ("pad(3s)", "cutoff"),
    ] {
        let errors = compile_errors(&format!("{patch}{PART}track t = p -> {call} -> master\n"));
        let text = messages(&errors);
        assert!(
            text.contains("E0346") && text.contains(&format!("`{wrong}`")),
            "{call}: {text}"
        );
    }
    let ws = compile_ok(&format!(
        "{patch}{PART}track t = p -> pad(cutoff = 600, decay = 250ms, drive = 50%, level = -3dB) -> master\n"
    ));
    let dev = ws
        .topology
        .devices
        .iter()
        .find(|d| d.spec.type_id == "patch.pad")
        .expect("patch device");
    let value_of = |id: &str| {
        let idx = dev
            .spec
            .params
            .iter()
            .find(|p| p.id == id)
            .expect("param")
            .index;
        param_value(&dev.param_values, idx)
    };
    assert_eq!(value_of("cutoff"), 600.0);
    assert_eq!(value_of("decay"), 0.25);
    assert_eq!(value_of("drive"), 0.5);
    assert_eq!(value_of("level"), -3.0);
}

#[test]
fn comparing_different_dimensions_is_an_error() {
    for src in [
        "let x = 1s == 1Hz",
        "let x = 1kHz > 999s",
        "let x = 2beats != 1s",
        "let x = (c4 + 3st) <= 3s",
        "fn f(x) = x\nlet x = f(3s) == f(3dB)",
        // A quantity never compares with a plain number (DESIGN 37).
        "let x = 1kHz == 1000",
        "let x = 120bpm == 120",
        "let x = 3dB > 2",
        "let x = 2beats > 1",
        "let x = span(score { | c4:w | }) == 4",
    ] {
        assert_eq!(code(src), "E0342", "{src}");
    }
    // Same dimensions compare; pitches and ratios are plain readings.
    assert!(matches!(
        value("let x = 1beats == 1beats"),
        muz_score::eval::Value::Bool(true)
    ));
    assert!(matches!(
        value("let x = c4 < 64"),
        muz_score::eval::Value::Bool(true)
    ));
    assert!(matches!(
        value("let x = 500ms < 1s"),
        muz_score::eval::Value::Bool(true)
    ));
    assert!(matches!(
        value("let x = 3dB > 2dB"),
        muz_score::eval::Value::Bool(true)
    ));
    assert!(matches!(
        value("let x = 50% == 0.5"),
        muz_score::eval::Value::Bool(true)
    ));
}

#[test]
fn faders_take_levels_in_db_only() {
    for fader in ["2beats", "200Hz", "3s", "50%"] {
        let errors = compile_errors(&format!(
            "{PART}track t = p -> synth.studio() -> master @ {fader}\n"
        ));
        assert!(
            errors.iter().any(|d| d.code == "E0309"),
            "{fader}: {}",
            messages(&errors)
        );
    }
    compile_ok(&format!(
        "{PART}track t = p -> synth.studio() -> master @ -6dB\n"
    ));
}

#[test]
fn quantity_rules_survive_late_binding_and_collection_access() {
    for src in [
        "let result = 1s + 1",
        "let one = 1\nlet result = 1s + one",
        "let result = [1s][0] + 1",
        "let t = { wait: 1s }\nlet result = t.wait + 1",
        "fn plus(x) = x + 1\nlet result = plus(1s)",
        "fn shift(x) = 0 - x\nlet result = shift(1s)",
        "let result = map([1s], fn(x) => x + 1)",
        "let result = [1s, 2s] == [1s, 2]",
        "let result = contains([1s, 2s], 1)",
        "let result = min([1s][0], 0)",
        "let result = clamp(1s, 0, 2s)",
        "let result = 2st - C4",
        "let result = 1 / 4beats",
    ] {
        assert_eq!(code(src), "E0342", "{src}");
        let errors = messages(&compile_errors(&format!("{PART}{src}\n")));
        assert!(
            errors.contains("E0201") || errors.contains("E0342"),
            "{src} {errors}"
        );
    }
    for src in [
        "let result = 1 / 4beats",
        "fn recip(x) = 1 / x\nlet result = recip(4beats)",
    ] {
        let errors = messages(&compile_errors(&format!("{PART}{src}\n")));
        assert!(errors.contains("1beats / 4"), "{errors}");
    }
    for src in [
        "let result = 1 / 0Hz",
        "fn recip(x) = 1 / x\nlet result = recip(0s)",
    ] {
        assert_eq!(code(src), "E0334");
    }
}

#[test]
fn a_deferred_product_keeps_its_dimension_until_the_operands_are_known() {
    use muz_score::eval::{DimHint::*, Value};
    for (body, expected, dim) in [
        ("1 / 2Hz", 0.5, Seconds),
        ("1 / 500ms", 2.0, Hz),
        ("50% / 2Hz", 0.25, Seconds),
        ("1 / [2Hz][0]", 0.5, Seconds),
        ("500ms + 0s", 0.5, Seconds),
        ("1beats / 4", 240000.0, Ticks),
        ("1/4beats", 240000.0, Ticks),
        ("50% * 2s", 1.0, Seconds),
        ("2s * 0", 0.0, Seconds),
        ("1s / 500ms", 2.0, None),
        ("C4 + 2st", 62.0, Pitch),
        ("C4 - 1st", 59.0, Pitch),
        ("2st + C4", 62.0, Pitch),
        ("C4 - C3", 12.0, None),
        ("2Hz * 1s", 2.0, None),
    ] {
        for src in [
            format!("let result = {body}"),
            format!("fn ident(x) = x\nlet result = ident({body})"),
        ] {
            let Value::Num {
                value, dim: actual, ..
            } = value(&src)
            else {
                panic!("{src}")
            };
            assert_eq!((value, actual), (expected, dim), "{src}");
            compile_ok(&format!("{PART}{src}\n"));
        }
    }
    compile_ok(&format!(
        "{PART}fn period(x) = 1 / x\nlet result = period(2Hz) + 1s\n"
    ));
}

#[test]
fn patch_uses_the_same_reciprocal_and_addition_rules() {
    let instrument = |expr: &str| {
        format!(
            "patch voice(period: Time = 2ms) : Instrument {{\n node osc1 = osc.saw({expr})\n out stereo(osc1)\n}}\n{PART}track t = p -> voice() -> master\n"
        )
    };
    compile_ok(&instrument("1 / period + 10Hz"));
    for expr in ["1 / period + 1", "1 / (period + 1)", "max(1 / period, 2s)"] {
        let e = messages(&compile_errors(&instrument(expr)));
        assert!(e.contains("incompatible dimensions"), "{expr} {e}");
    }
}

#[test]
fn patch_domains_follow_the_declared_type_even_with_misleading_names() {
    use muz_types::ParamUnit::*;
    let patch = "patch voice(rate_ms: Freq = 440Hz, pitch_db: Time = 1s, cutoff_hz: Ratio = 50%, gain_s: Db = -6dB) : Instrument {\n node o = osc.saw(rate_ms)\n out stereo(o * cutoff_hz)\n}\n";
    let ws = compile_ok(&format!(
        "{patch}{PART}track t = p -> voice(rate_ms = 1kHz, pitch_db = 500ms, cutoff_hz = 25%, gain_s = -3dB) -> master\n"
    ));
    let dev = ws
        .topology
        .devices
        .iter()
        .find(|d| d.spec.type_id == "patch.voice")
        .unwrap();
    for (p, (unit, v)) in
        dev.spec
            .params
            .iter()
            .zip([(Hz, 1000.0), (Seconds, 0.5), (Scalar, 0.25), (Db, -3.0)])
    {
        assert_eq!(p.domain.storage, unit);
        assert_eq!(param_value(&dev.param_values, p.index), v);
    }
}

#[test]
fn mute_floors_require_supported_db_and_silence_is_explicit() {
    let body = |windows: &str| {
        format!("{PART}track t = p -> synth.studio() -> master\nmute [t] during {windows}\n")
    };
    for window in [
        "window(1beats, 2beats, floor_db = -1000dB)",
        "window(1beats, 2beats, floor = 1dB)",
        "window(1beats, 2beats, 0beats, -161dB)",
        "window(1beats, 2beats, floor_db = 0Hz)",
        "{start: 1beats, end: 2beats, floor: -161dB}",
        "{start: 1beats, end: 2beats, silent: 1}",
        "[window(1beats, 2beats), {start: 3beats, end: 4beats, floor_db: 0.1dB}]",
    ] {
        let errors = compile_errors(&body(window));
        assert!(
            errors.iter().any(|d| d.code.as_str() == "E0308"),
            "{window}: {}",
            messages(&errors)
        );
    }
    let ws = compile_ok(&body(
        "[window(0beats, 1beats, floor_db = -160dB), window(1beats, 2beats, silent = true), window(3beats, 4beats, floor_db = 0dB)]",
    ));
    let lanes = &ws.topology.automations;
    let silent = lanes
        .iter()
        .find(|a| a.node_path == "t.mute.gain_linear")
        .unwrap();
    assert_eq!(silent.waypoints.len(), 4);
    assert_eq!(silent.waypoints[0].0.0, 0);
    assert_eq!(silent.waypoints[3].0.0, 2 * muz_types::CANONICAL_PPQ);
    assert!(lanes.iter().any(|a| a.node_path == "t.mute.gain_db"));
    assert_eq!(
        param("let d = fx.gain(gain_linear = 50%)", "gain_linear"),
        0.5
    );
    assert_eq!(param("let d = fx.gain(level = -3dB)", "gain_db"), -3.0);
}
