//! Regressions found while verifying the strict evaluator: arithmetic on two
//! numbers of unrelated dimensions, and `automate ... = curve(...)` values and
//! positions, which used to skip the unit checks ramp endpoints get.
#![allow(non_snake_case)]

mod S_eval_common;

use S_eval_common::*;
use muz_score::eval::{DimHint, Value};
use muz_types::CANONICAL_PPQ;

fn num(src: &str) -> (f64, DimHint) {
    match value(src) {
        Value::Num { value, dim, .. } => (value, dim),
        other => panic!("`{src}` should be a number, got {other:?}"),
    }
}

#[test]
fn arithmetic_on_unrelated_dimensions_is_an_error() {
    for src in [
        "let x = 1s + 1Hz",
        "let x = 1s - 1Hz",
        "let x = c4 + 3s",
        "let x = 2s * 3dB",
        "let x = 1beats * 1beats",
        "let x = 2s / 1beats",
        "let x = 5s % 2Hz",
        "let x = 5 % 2s",
        // Through a function, where the static checker cannot see the units.
        "fn add(a, b) = a + b\nlet x = add(1s, 1Hz)",
    ] {
        let error = failure(src);
        assert_eq!(
            error.code().map(|c| c.as_str()),
            Some("E0342"),
            "{src}: {}",
            error.message
        );
        assert!(error.span.is_some(), "{src}: no span");
    }
}

#[test]
fn arithmetic_that_means_something_keeps_or_derives_its_dimension() {
    assert_eq!(num("let x = 1s + 250ms"), (1.25, DimHint::Seconds));
    assert_eq!(code("let x = 2s + 1"), "E0342");
    assert_eq!(num("let x = c4 + 3st"), (63.0, DimHint::Pitch));
    assert_eq!(num("let x = 3st + c4"), (63.0, DimHint::Pitch));
    assert_eq!(num("let x = 5Hz * 2s"), (10.0, DimHint::None));
    assert_eq!(num("let x = 50% * 2s"), (1.0, DimHint::Seconds));
    assert_eq!(num("let x = 2s * 50%"), (1.0, DimHint::Seconds));
    // The reciprocal of time is frequency and vice versa.
    assert_eq!(num("let x = 1 / 2s"), (0.5, DimHint::Hz));
    assert_eq!(num("let x = 220 / 440Hz"), (0.5, DimHint::Seconds));
    assert_eq!(num("let x = 4s / 2s"), (2.0, DimHint::None));
    assert_eq!(num("let x = 4s / 2"), (2.0, DimHint::Seconds));
    let (v, d) = num("let x = 5beats % 2beats");
    assert_eq!((v, d), (CANONICAL_PPQ as f64, DimHint::Ticks));
    // `float` strips the dimension for code that wants the raw magnitude.
    assert_eq!(num("let x = float(1s) + float(1Hz)"), (2.0, DimHint::None));
}

fn gain_piece(automate: &str) -> String {
    format!(
        "{PART}track t = p -> synth.studio() -> [comp(id = \"c\"), fx(\"fx.gain\", {{ id: \"g\" }})] -> master\n{automate}\n"
    )
}

fn waypoint_values(automate: &str) -> Vec<(i64, f32)> {
    let ws = compile_ok(&gain_piece(automate));
    ws.topology.automations[0]
        .waypoints
        .iter()
        .map(|w| (w.0.0, w.1))
        .collect()
}

#[test]
fn automation_curve_values_are_read_in_the_parameter_unit() {
    // `5ms` on an `_ms` parameter is 5, as it is for a ramp, not 0.005.
    assert_eq!(
        waypoint_values("automate t.c.attack_ms = curve([[0beats, 5ms], [4beats, 20ms]])"),
        vec![(0, 5.0), (4 * CANONICAL_PPQ, 20.0)]
    );
    // A level in Hz on a dB parameter is an error, not -3 dB.
    let errors = compile_errors(&gain_piece(
        "automate t.g.gain_db = curve([[0beats, -3Hz], [4beats, 0Hz]])",
    ));
    assert_eq!(errors[0].code, "E0346", "{}", messages(&errors));
    // Plain numbers stay in the parameter's own unit.
    assert_eq!(
        waypoint_values("automate t.g.gain_db = curve([[0, -12], [4, 0]])"),
        vec![(0, -12.0), (4 * CANONICAL_PPQ, 0.0)]
    );
}

#[test]
fn automation_curve_positions_are_score_time() {
    // Seconds used to be read as beats.
    let errors = compile_errors(&gain_piece(
        "automate t.g.gain_db = curve([[0s, -12dB], [2s, 0dB]])",
    ));
    assert_eq!(errors[0].code, "E0346", "{}", messages(&errors));
    // A plain position beside beats is beats, not ticks.
    assert_eq!(
        waypoint_values(
            "automate t.g.gain_db = curve([[0beats, -12dB], [2, -6dB], [4beats, 0dB]])"
        ),
        vec![
            (0, -12.0),
            (2 * CANONICAL_PPQ, -6.0),
            (4 * CANONICAL_PPQ, 0.0)
        ]
    );
}

#[test]
fn a_curve_mixes_no_dimensions() {
    for src in [
        "let c = curve([[0s, 1], [4beats, 2]])",
        "let c = curve([[0, 1dB], [4, 2Hz]])",
        // A plain value beside times: seconds or milliseconds?
        "let c = curve([[0, 5ms], [4, 10]])",
        "let c = curve_add(curve([[0, 1dB]]), curve([[0, 1Hz]]))",
        "let c = curve_add(curve([[0s, 1]]), curve([[0beats, 1]]))",
        "let c = curve([[0, 1dB], [4, 2dB]]).map(fn(y, x) => if x > 1 { y } else { 1Hz })",
    ] {
        assert_eq!(code(src), "E0342", "{src}");
    }
    // A plain zero is the same in any unit.
    value("let c = curve([[0, 0], [4, 10ms]])");
    // A curve keeps its value dimension through `points`, `map` and `curve_add`.
    assert!(matches!(
        value("let c = curve([[0, -3dB], [4, 0dB]]).points[0][1]"),
        Value::Num {
            dim: DimHint::Db,
            ..
        }
    ));
    assert!(matches!(
        value("let c = curve_add(curve([[0, -3dB], [4, 0dB]]), 1dB).points[1][1]"),
        Value::Num { value, dim: DimHint::Db, .. } if value == 1.0
    ));
    assert!(matches!(
        value("let c = curve([[0, 1Hz]]).map(fn(y, x) => y * 2).points[0][1]"),
        Value::Num { value, dim: DimHint::Hz, .. } if value == 2.0
    ));
}

#[test]
fn slices_and_fractional_positions_are_checked_like_indices() {
    for (src, index) in [
        ("let x = [1, 2, 3][1..9]", 9),
        ("let x = [1, 2, 3][4..4]", 4),
        ("let x = [1, 2, 3][2..1]", 1),
        ("let x = [1, 2, 3][-1..2]", -1),
    ] {
        assert_eq!(
            kind(src),
            muz_score::eval::EvalErrorKind::IndexOutOfRange { index, len: 3 },
            "{src}"
        );
    }
    for src in [
        "let x = [1, 2, 3][1.6]",
        "let x = [1, 2, 3][0.5..2]",
        "let x = [1, 2, 3][0..1.5]",
        "let x = \"abc\"[0.4]",
    ] {
        assert_eq!(code(src), "E0330", "{src}");
    }
    assert!(matches!(value("let x = [1, 2, 3][3..3]"), Value::List(xs) if xs.is_empty()));
    assert!(matches!(value("let x = [1, 2, 3][0..3]"), Value::List(xs) if xs.len() == 3));
    assert_eq!(num("let x = [1, 2, 3][2.0]").0, 3.0);
}

fn single_note(src: &str) -> muz_score::eval::PatternNote {
    match value(src) {
        Value::Pattern(p) => p.notes[0].clone(),
        other => panic!("`{src}` should be a pattern, got {other:?}"),
    }
}

#[test]
fn pattern_builders_check_units_and_ranges() {
    // A time in seconds used to be read as beats, a pitch of any dimension as
    // a MIDI number, and out-of-range velocities, gates and counts clamped.
    for (src, wanted) in [
        ("let x = note(c4, 1s)", "E0346"),
        ("let x = note(c4, 1Hz)", "E0346"),
        ("let x = note(1s, 1beats)", "E0346"),
        ("let x = note(\"h4\", 1beats)", "E0327"),
        ("let x = note(c4, 0beats)", "E0347"),
        ("let x = note(c4, 1beats, velocity = 3dB)", "E0346"),
        ("let x = note(c4, 1beats, 100)", "E0347"),
        ("let x = note(c4, 1beats, gate = 3)", "E0347"),
        ("let x = chord([c4, 2s], 1beats)", "E0346"),
        ("let x = chord([c4, e4], 2s)", "E0346"),
        ("let x = rest(1s)", "E0346"),
        ("let x = rest(-1)", "E0347"),
        ("let x = note(c4, 1beats).transpose(2s)", "E0346"),
        ("let x = note(c4, 1beats).shift(1s)", "E0346"),
        ("let x = note(c4, 1beats).gate(2s)", "E0346"),
        ("let x = note(c4, 1beats).gate(72)", "E0347"),
        ("let x = note(c4, 1beats).vel(1.5)", "E0347"),
        ("let x = note(c4, 1beats).scale_vel(1dB)", "E0346"),
        ("let x = note(c4, 1beats).repeat(2.5)", "E0347"),
        ("let x = note(c4, 1beats).repeat(-1)", "E0347"),
        ("let x = note(c4, 1beats) * 2.5", "E0347"),
        ("let x = note(c4, 2beats).slice(1beats, 0.5beats)", "E0347"),
        ("let x = note(c4, 2beats).slice(1s)", "E0346"),
    ] {
        assert_eq!(code(src), wanted, "{src}");
    }
    let n = single_note("let x = note(c4, 0.5, velocity = 50%, gate = 0.5)");
    assert_eq!(
        (n.dur_ticks, n.velocity, n.gate),
        (CANONICAL_PPQ / 2, 0.5, 0.5)
    );
    let n = single_note("let x = note(\"e4\", 2beats).transpose(1st).shift(1)");
    assert_eq!(
        (n.at_ticks, n.dur_ticks),
        (CANONICAL_PPQ, 2 * CANONICAL_PPQ)
    );
    assert!(matches!(n.pitch, muz_score::PitchSpec::Midi(m) if m == 65.0));
    match value("let x = note(c4, 1beats) * 3") {
        Value::Pattern(p) => assert_eq!(p.notes.len(), 3),
        other => panic!("{other:?}"),
    }
}

#[test]
fn math_builtins_keep_or_reject_dimensions() {
    for src in [
        "let x = sin(1s)",
        "let x = sqrt(4Hz)",
        "let x = pow(2s, 2)",
        "let x = exp(1dB)",
        "let x = midi_to_hz(1s)",
        "let x = hz_to_midi(2s)",
        "let x = db_to_lin(3Hz)",
        "let x = lin_to_db(2dB)",
        "let x = detune(3s)",
    ] {
        assert_eq!(code(src), "E0346", "{src}");
    }
    assert_eq!(code("let x = sum([1s, 2Hz])"), "E0342");
    assert_eq!(code("let x = mod(5s, 2Hz)"), "E0342");
    assert_eq!(code("let x = 1 .. 2Hz + 1s"), "E0342");
    assert_eq!(code("let x = 1s .. 2Hz"), "E0342");
    assert_eq!(code("let x = sum([1s, 2s, 1])"), "E0342");
    assert_eq!(num("let x = sum([1s, 2s, 1s])"), (4.0, DimHint::Seconds));
    assert_eq!(num("let x = sum([])"), (0.0, DimHint::None));
    assert_eq!(num("let x = mod(5beats, 2beats)").1, DimHint::Ticks);
    assert_eq!(num("let x = sin(0)"), (0.0, DimHint::None));
    assert_eq!(num("let x = sqrt(25%)"), (0.5, DimHint::None));
    assert_eq!(num("let x = midi_to_hz(a4)"), (440.0, DimHint::Hz));
    assert_eq!(num("let x = db_to_lin(0dB)"), (1.0, DimHint::None));
    // Rounding keeps the dimension, and score time rounds in beats.
    assert_eq!(num("let x = floor(2.5s)"), (2.0, DimHint::Seconds));
    assert_eq!(
        num("let x = round(2.5beats)"),
        (3.0 * CANONICAL_PPQ as f64, DimHint::Ticks)
    );
    assert_eq!(
        num("let x = ceil(0.25beats)"),
        (CANONICAL_PPQ as f64, DimHint::Ticks)
    );
    assert_eq!(code("let x = 1 .. 2beats"), "E0342");
    assert!(matches!(
        value("let x = 1beats .. 2beats"),
        Value::Range { start, dim: DimHint::Ticks, .. } if start == CANONICAL_PPQ as f64
    ));
}

#[test]
fn range_takes_whole_plain_numbers() {
    for (src, wanted) in [
        ("let x = range(0, 1, 0.25)", "E0347"),
        ("let x = range(2.5)", "E0347"),
        ("let x = range(0beats, 2beats)", "E0346"),
        ("let x = range(0s .. 2s)", "E0346"),
        ("let x = range(0, 10, 0)", "E0335"),
        ("let x = range(1000000)", "E0347"),
    ] {
        assert_eq!(code(src), wanted, "{src}");
    }
    assert!(matches!(value("let x = range(0, 6, 2)"), Value::List(xs) if xs.len() == 3));
    assert!(matches!(value("let x = range(1 .. 4)"), Value::List(xs) if xs.len() == 3));
    assert!(matches!(value("let x = range(3, 0, -1)"), Value::List(xs) if xs.len() == 3));
}

#[test]
fn at_takes_a_whole_bar_and_a_beat_inside_it() {
    // `form a:2` in 4/4: bar 1 beat 5 used to be bar 2 beat 1.
    for (check, wanted) in [
        ("check at(\"a\", 1, 5) == 4beats", "past the end of its bar"),
        ("check at(\"a\", 3, 2) == 0beats", "outside section"),
        ("check at(\"a\", 1.5, 1) == 2beats", "`at` `bar` must be"),
        ("check at(\"a\", 1, 2beats) == 1beats", "plain beat number"),
        ("check at(\"a\", 0, 1) == 0beats", "outside section"),
    ] {
        let errors = compile_errors(&format!("{PART}{check}\n"));
        assert!(
            messages(&errors).contains(wanted),
            "{check}: {}",
            messages(&errors)
        );
    }
    compile_ok(&format!(
        "{PART}check at(\"a\", 1, 4.5) == 3.5beats\ncheck at(\"a\", 2, 1) == 4beats\ncheck at(\"a\", 3, 1) == 8beats\n"
    ));
}

#[test]
fn conditions_are_true_or_false_not_truthy() {
    for src in [
        "let x = if 3 { 1 } else { 2 }",
        "let x = if \"no\" { 1 } else { 2 }",
        "let x = if null { 1 } else { 2 }",
        "let x = !3",
        "let x = 1 && 2",
        "let x = true && 3",
        "let x = false || [1]",
        "let x = filter([1, 2], fn(v) => v)",
        "let x = any([1, 2], fn(v) => v)",
        "let x = all([1, 2], fn(v) => v)",
        "let x = find([1, 2], fn(v) => v)",
        "let x = note(c4, 1beats).filter_notes(fn(n) => n.pitch)",
    ] {
        assert_eq!(code(src), "E0327", "{src}");
    }
    assert!(matches!(
        value("let x = if 1 < 2 && !false { true } else { false }"),
        Value::Bool(true)
    ));
    // Short-circuiting still skips the right operand.
    assert!(matches!(
        value("let x = false && undefined_name"),
        Value::Bool(false)
    ));
    assert!(matches!(
        value("let x = filter([1, 2, 3], fn(v) => v > 1)"),
        Value::List(xs) if xs.len() == 2
    ));
}

#[test]
fn a_declared_return_type_is_checked_at_run_time() {
    // The static checker cannot see through a parameter.
    let error = failure("fn g(x): Freq = x\nlet y = g(3s)");
    assert_eq!(
        error.code().map(|c| c.as_str()),
        Some("E0350"),
        "{}",
        error.message
    );
    assert!(
        error.message.contains("`g(...)` is declared `Freq`"),
        "{}",
        error.message
    );
    assert_eq!(num("fn g(x): Freq = x\nlet y = g(3Hz)"), (3.0, DimHint::Hz));
    assert_eq!(num("fn g(x): Freq = x\nlet y = g(3)"), (3.0, DimHint::None));
    let errors = compile_errors("fn g(x): Pattern = x\nlet y = g(3)\n");
    assert!(
        messages(&errors).contains("declared `Pattern`"),
        "{}",
        messages(&errors)
    );
}

/// Evaluates `item` as a `with` item after binding the `fn`s of `prelude`,
/// as `use "std/perform.mz"` binds its pattern functions.
fn with_item(prelude: &str, item: &str) -> Result<Value, (String, Option<&'static str>)> {
    let parsed = muz_syntax::parse("probe.mz", &format!("{prelude}\nlet probe = {item}\n"));
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let mut eval = muz_score::eval::Evaluator::new(std::path::PathBuf::from("."));
    eval.current_module = "probe.mz".to_owned();
    let mut expr = None;
    for it in &parsed.file.items {
        match it {
            muz_syntax::Item::Fn(fd) => {
                let f = Value::function(
                    fd.params.clone(),
                    muz_score::eval::ClosureBody::Block {
                        stmts: fd.body.clone(),
                        tail: fd.tail.clone(),
                    },
                    "probe.mz".to_owned(),
                    fd.return_ty.clone(),
                );
                eval.module_env_mut("probe.mz")
                    .insert(fd.name.name.clone(), f);
            }
            muz_syntax::Item::Let(ld) => expr = Some(ld.value.clone()),
            _ => {}
        }
    }
    eval.eval_with_item("probe.mz", &expr.expect("item"))
        .map_err(|m| {
            (
                m,
                eval.take_error().and_then(|e| e.code()).map(|c| c.as_str()),
            )
        })
}

#[test]
fn a_with_item_resolves_built_in_modifiers_first_and_must_be_a_modifier() {
    // A pattern function named like a modifier, as std/perform.mz defines.
    let shadow =
        "fn flam(pattern, spread = 0.02) = pattern\nfn swing(pattern, amount = 0.6) = pattern";
    for item in ["flam(25ms)", "swing(66%)"] {
        assert!(
            matches!(with_item(shadow, item), Ok(Value::Modifier(_))),
            "{item}: {:?}",
            with_item(shadow, item)
        );
    }
    // Outside `with`, the binding still wins.
    assert!(matches!(
        with_item(shadow, "[flam(note(c4, 1beats))]"),
        Err((_, Some("E0353")))
    ));
    for (item, wanted) in [
        ("nosuch_mod(3)", "E0321"),
        ("gate(72)", "E0347"),
        ("humanize(tiem = 5ms)", "E0323"),
        ("3", "E0353"),
        ("note(c4, 1beats)", "E0353"),
    ] {
        match with_item("", item) {
            Err((message, code)) => assert_eq!(code, Some(wanted), "{item}: {message}"),
            Ok(v) => panic!("{item} should fail, got {v:?}"),
        }
    }
    assert!(matches!(
        with_item("fn feel() = [swing(60%), gate(90%)]", "feel()"),
        Ok(Value::List(xs)) if xs.len() == 2
    ));
    assert!(matches!(
        with_item("", "{ vibrato_rate_hz: 5Hz }"),
        Ok(Value::Record(_))
    ));
}

#[test]
fn catalogue_parameters_outside_their_range_are_errors() {
    // The engine would clamp these: a typo must not become +24 dB.
    for src in [
        "let x = fx(\"fx.gain\", { gain_db: 500dB })",
        "let x = fx(\"fx.reverb\", { mix: 150% })",
        "let x = synth.studio(cutoff_hz = 50kHz)",
        "let x = synth.studio(gain_db = -100dB)",
    ] {
        assert_eq!(code(src), "E0347", "{src}");
    }
    assert_eq!(
        param("let x = fx(\"fx.gain\", { gain_db: 24dB })", "gain_db"),
        24.0
    );
    assert_eq!(
        param("let x = fx(\"fx.reverb\", { mix: 100% })", "mix"),
        1.0
    );
    // A patch parameter's scale comes from its type, not from a range.
    compile_ok(&format!(
        "patch vib(rate: Freq = 5Hz) : Instrument {{\n  out stereo(osc.sine(note.freq * (1.0 + 0.01 * osc.sine(rate))))\n}}\n{PART}track t = p -> vib(rate = 5.2Hz) -> master\n"
    ));
}

#[test]
fn sampler_and_plugin_constructors_reject_what_they_used_to_drop() {
    for (src, wanted) in [
        ("let x = sampler.sfz(3)", "E0327"),
        ("let x = sampler.sfz(\"a.sfz\", \"b.sfz\")", "E0327"),
        (
            "let x = plugin(\"com.example.synth\", { stat: \"a.state\" })",
            "E0323",
        ),
        (
            "let x = plugin(\"com.example.synth\", { offline: 1 })",
            "E0327",
        ),
        (
            "let x = plugin(\"com.example.synth\", { params: { p12: \"x\" } })",
            "E0327",
        ),
        (
            "let x = plugin(\"com.example.synth\", { bend_range: { up: 2, dwn: 2 } })",
            "E0323",
        ),
        (
            "let x = plugin(\"com.example.synth\", { voice_mode: \"Bogus\" })",
            "E0327",
        ),
        ("let x = plugin(\"com.example.synth\", 3)", "E0327"),
        ("let x = plugin({ offline: true })", "E0326"),
    ] {
        assert_eq!(code(src), wanted, "{src}");
    }
    let Value::Device(d) = value(
        "let x = plugin(\"com.example.synth\", { offline: true, p7: 0.5, params: { cutoff: 0.25 }, bend_range: { up: 12 } })",
    ) else {
        panic!("a plugin device");
    };
    assert_eq!(d.plugin_bundle_id.as_deref(), Some("com.example.synth"));
    let extra = d.extra.as_ref().expect("plugin options");
    assert!(extra.offline_render);
    assert_eq!(extra.clap_param_values, vec![(7, 0.5)]);
    assert_eq!(extra.plugin_named_params, vec![("cutoff".to_owned(), 0.25)]);
    assert_eq!(extra.plugin_bend_range, Some((12.0, 12.0)));
}
