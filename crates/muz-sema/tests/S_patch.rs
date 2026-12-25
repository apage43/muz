#![allow(non_snake_case)]
//! Patch lowering: unsupported expressions, operator argument binding, delay pairing,
//! structural checks, per-instance compile-time values, and the stateful-operator rule.

use muz_sema::{
    DimType, PatchExternData, PatchInstance, PatchInstanceValue, QueryDb,
    automated_compile_time_param_error, compile_patch_instance, compile_patch_with_extern,
};
use muz_syntax::{Item, PatchDecl};
use muz_types::{ByteSpan, Diagnostic, PatchOp, PatchProgram};
use std::collections::{BTreeMap, BTreeSet};

fn diags(src: &str) -> Vec<Diagnostic> {
    QueryDb::check_source_once("probe.mz", src).diagnostics
}

fn codes(src: &str) -> Vec<String> {
    diags(src).into_iter().map(|d| d.code.to_string()).collect()
}

/// Asserts `src` produces exactly one diagnostic with `code`, whose message contains `needle`.
fn expect_one(src: &str, code: &str, needle: &str) {
    let ds = diags(src);
    assert_eq!(ds.len(), 1, "expected one {code} for:\n{src}\ngot {ds:#?}");
    assert_eq!(ds[0].code, code, "{ds:#?}");
    assert!(
        ds[0].message.contains(needle),
        "message `{}` lacks `{needle}`",
        ds[0].message
    );
}

fn clean_program(src: &str, name: &str) -> PatchProgram {
    let a = QueryDb::check_source_once("probe.mz", src);
    assert!(a.diagnostics.is_empty(), "{:#?}", a.diagnostics);
    a.patches[name].program.clone()
}

fn patch_decl(src: &str, name: &str) -> PatchDecl {
    let a = QueryDb::check_source_once("probe.mz", src);
    a.ast
        .items
        .iter()
        .find_map(|it| match it {
            Item::Patch(p) if p.name.name == name => Some(p.clone()),
            _ => None,
        })
        .expect("patch declared")
}

/// Tiny reference evaluator for the stateless ops these tests produce.
fn eval(prog: &PatchProgram, params: &[f32], audio_l: f32) -> (f32, f32) {
    let mut r = vec![0.0_f32; prog.ops.len()];
    for (i, op) in prog.ops.iter().enumerate() {
        r[i] = match op {
            PatchOp::Const(v) => *v,
            PatchOp::Param(p) => params[p.0 as usize],
            PatchOp::AudioInL => audio_l,
            PatchOp::Add(a, b) => r[*a as usize] + r[*b as usize],
            PatchOp::Sub(a, b) => r[*a as usize] - r[*b as usize],
            PatchOp::Mul(a, b) => r[*a as usize] * r[*b as usize],
            other => panic!("unexpected op {other:?}"),
        };
    }
    (r[prog.out_left as usize], r[prog.out_right as usize])
}

fn wrap(body: &str) -> String {
    format!("patch p(amt: Ratio = 50%, cut: Freq = 1kHz) : Instrument {{\n{body}\n}}\n")
}

// --- finding 3: unsupported expressions and unknown fields ---------------------------

#[test]
fn unsupported_expressions_are_errors_not_zero() {
    for (expr, what) in [
        ("amt > 0.25", "comparison `>`"),
        ("amt == 0.25", "comparison `==`"),
        ("note.age % 0.5s", "modulo `%`"),
        ("if amt > 0.25 { 1.0 } else { 0.5 }", "`if` expression"),
        ("[1.0, 2.0][0]", "indexing"),
        ("[1.0, 2.0]", "reading list `g`"),
        ("fn(x) => x", "a lambda"),
        ("\"loud\"", "a string literal"),
        ("{ a: 1 }", "a record literal"),
    ] {
        let src = wrap(&format!(
            "  node o = osc.saw(note.freq)\n  let g = {expr}\n  out stereo(o * g)"
        ));
        let ds = diags(&src);
        assert!(
            ds.iter()
                .any(|d| d.code == "E0230" && d.message.contains(what)),
            "`{expr}` must be E0230 mentioning {what}; got {ds:#?}"
        );
    }
}

#[test]
fn unsupported_expression_in_compile_time_slot_is_error() {
    let src =
        wrap("  out stereo(osc.saw(note.freq) * env.adsr(1ms, if amt > 0.2 { 1s } else { 2s }))");
    assert!(
        codes(&src).contains(&"E0230".to_owned()),
        "{:#?}",
        diags(&src)
    );
}

#[test]
fn unknown_field_access_is_error() {
    let src = wrap("  node o = osc.saw(note.freq)\n  out stereo(o + o.nonexistent_field)");
    expect_one(&src, "E0231", "`o` has no field `nonexistent_field`");
    let src = wrap("  out stereo(osc.saw(note.freq).level)");
    expect_one(&src, "E0231", "no field `level`");
    // An unbound root may be an imported module the first pass cannot see; the complete
    // compile, which is given the module's bindings, reports it.
    let src = wrap("  out stereo(nomod.thing)");
    assert!(diags(&src).is_empty(), "{:#?}", diags(&src));
    let mut ds = Vec::new();
    compile_patch_with_extern(
        "probe.mz",
        &patch_decl(&src, "p"),
        &BTreeSet::new(),
        &BTreeMap::new(),
        &PatchExternData {
            complete: true,
            ..PatchExternData::default()
        },
        &mut ds,
    );
    assert_eq!(ds.len(), 1, "{ds:#?}");
    assert_eq!(ds[0].code, "E0203", "{ds:#?}");
    assert!(ds[0].message.contains("undefined identifier `nomod`"));
}

#[test]
fn boolean_operators_lower_exactly_on_bool_operands() {
    let src = "patch b(x: Bool = true, y: Bool = false) : Fx {\n  out stereo(audio.in_l * (x && y), audio.in_l * (x || !y))\n}\n";
    let prog = clean_program(src, "b");
    for (x, y) in [(0.0, 0.0), (0.0, 1.0), (1.0, 0.0), (1.0, 1.0)] {
        let (l, r) = eval(&prog, &[x, y], 2.0);
        let and = if x != 0.0 && y != 0.0 { 1.0 } else { 0.0 };
        let or = if x != 0.0 || y == 0.0 { 1.0 } else { 0.0 };
        assert_eq!((l, r), (2.0 * and, 2.0 * or), "x={x} y={y}");
    }
    let src = wrap("  out stereo(osc.saw(note.freq) * (amt && 1.0))");
    expect_one(&src, "E0201", "expects `Bool` operands");
}

// --- finding 4: operator argument binding ---------------------------------------------

#[test]
fn unknown_named_argument_is_error_with_candidate() {
    let src = wrap(
        "  node o = osc.saw(note.freq)\n  out stereo(filter.svf_lp(o, cutof = 2kHz, q = 0.8))",
    );
    expect_one(&src, "E0232", "did you mean `cutoff`");
    let src =
        wrap("  node o = osc.saw(note.freq)\n  out stereo(filter.svf_lp(o, 2kHz, bogus = 1))");
    expect_one(
        &src,
        "E0232",
        "unknown argument `bogus` for `filter.svf_lp`",
    );
    let src = wrap("  out stereo(osc.saw(note.freq), q = 3)");
    expect_one(&src, "E0232", "unknown argument `q` for `stereo`");
}

#[test]
fn duplicate_and_surplus_and_missing_arguments_are_errors() {
    let src = wrap(
        "  node o = osc.saw(note.freq)\n  out stereo(filter.svf_lp(o, cutoff = 1kHz, cutoff = 2kHz))",
    );
    expect_one(&src, "E0233", "`cutoff`");
    let src = wrap(r#"  out stereo(lfo.sync(wave = "sine", waveform = "triangle"))"#);
    expect_one(&src, "E0233", "`wave`");
    let src = wrap("  out stereo(osc.sine(2Hz, 3, 4, 5))");
    expect_one(&src, "E0234", "at most 1 arguments, found 4");
    let src = wrap("  node o = osc.saw(note.freq)\n  out stereo(filter.svf_lp(o, 2kHz, 0.7, 9))");
    expect_one(&src, "E0234", "at most 3");
    let src = wrap("  out stereo(filter.svf_lp(cutoff = 2kHz))");
    expect_one(&src, "E0235", "missing required argument `input`");
    let src = wrap("  out stereo(osc.sine())");
    expect_one(&src, "E0235", "`freq`");
}

#[test]
fn named_argument_consumes_its_positional_slot() {
    let src = "patch p() : Instrument {\n  node o = osc.saw(note.freq)\n  out stereo(filter.svf_lp(input = o, 2kHz))\n}\n";
    let prog = clean_program(src, "p");
    let Some(PatchOp::FilterSvfLp {
        input,
        cutoff_hz,
        q,
        ..
    }) = prog
        .ops
        .iter()
        .find(|op| matches!(op, PatchOp::FilterSvfLp { .. }))
        .cloned()
    else {
        panic!("no svf");
    };
    assert!(matches!(prog.ops[input as usize], PatchOp::OscSaw { .. }));
    assert_eq!(prog.ops[cutoff_hz as usize], PatchOp::Const(2000.0));
    assert_eq!(prog.ops[q as usize], PatchOp::Const(0.707));

    // A named argument in the middle: the positional after it fills the next free slot.
    let src = "patch p() : Instrument {\n  node o = osc.saw(note.freq)\n  out stereo(filter.svf_lp(o, cutoff = 3kHz, 0.9))\n}\n";
    let prog = clean_program(src, "p");
    let Some(PatchOp::FilterSvfLp { cutoff_hz, q, .. }) = prog
        .ops
        .iter()
        .find(|op| matches!(op, PatchOp::FilterSvfLp { .. }))
        .cloned()
    else {
        panic!("no svf");
    };
    assert_eq!(prog.ops[cutoff_hz as usize], PatchOp::Const(3000.0));
    assert_eq!(prog.ops[q as usize], PatchOp::Const(0.9));
}

#[test]
fn every_dimensioned_argument_is_checked() {
    for body in [
        "  out stereo(osc.sine(120bpm))",
        "  out stereo(osc.square(note.freq, duty = 3s))",
        "  out stereo(filter.svf_lp(osc.saw(note.freq), 2kHz, q = 440Hz))",
        "  out stereo(waveguide.string(noise.white(), note.freq, feedback = 5s))",
        "  out stereo(waveguide.string(noise.white(), note.freq, damping = 2kHz))",
        "  out stereo(clip(osc.saw(note.freq), 3s, 1))",
        "  out stereo(clip(osc.saw(note.freq), -1, 9Hz))",
        "  out stereo(slew(osc.saw(note.freq), 1kHz))",
        "  out stereo(resonator(noise.white(), note.freq, 3Hz))",
        "  out stereo(hold(noise.white(), 10ms))",
        "  out stereo(osc.saw(note.freq) * env.adsr(1ms, 100ms, 70%, 2kHz))",
        "  out stereo(osc.saw(note.freq) * env.adsr(1ms, 100ms, 3s, 20ms))",
        "  out stereo(osc.saw(note.freq * detune(30Hz)))",
        "  out stereo(osc.saw(note.freq) * keys_held(gap = 3Hz))",
        "  out stereo(exp2(cut))",
        "  out stereo(osc.saw(note.freq) * lfo.sync(1s))",
        "  out stereo(osc.saw(note.freq) * lfo.sync(1.75))",
    ] {
        let src = wrap(body);
        let ds = diags(&src);
        assert!(
            ds.iter().any(|d| d.code == "E0201"),
            "expected E0201 for `{body}`, got {ds:#?}"
        );
    }
}

#[test]
fn compile_time_slot_rejects_runtime_signals() {
    let src = wrap("  out stereo(osc.saw(note.freq) * env.adsr(note.age, 100ms, 70%, 200ms))");
    expect_one(&src, "E0236", "`note.age` is not a compile-time constant");
    let src = wrap("  node lfo = osc.sine(2Hz)\n  out stereo(clip(lfo, lfo, 1))");
    expect_one(&src, "E0236", "signal `lfo`");
    let src = wrap("  out stereo(osc.saw(note.freq) * env.adsr(1ms, missing_name, 70%, 20ms))");
    expect_one(&src, "E0203", "`missing_name`");
    let src = wrap("  out stereo(osc.saw(note.freq) * env.adsr(1ms, 1s / 0, 70%, 20ms))");
    expect_one(&src, "E0246", "division by zero");
}

#[test]
fn enumerated_arguments_reject_unknown_values() {
    let src = wrap("  out stereo(osc(\"sinee\", note.freq))");
    expect_one(&src, "E0237", "\"sinee\"");
    let src = wrap("  out stereo(osc(9, note.freq))");
    expect_one(&src, "E0237", "9");
    let src = wrap("  out stereo(lfo.sync(1beats, wave = \"squiggle\"))");
    expect_one(&src, "E0237", "squiggle");
    let src = wrap(
        "  node s = shape(osc.saw(note.freq), [[-1, -1], [1, 1]], quality = \"fancy\")\n  out stereo(s)",
    );
    expect_one(&src, "E0237", "fancy");
    // A bare enum word is read from syntax.
    let prog = clean_program(&wrap("  out stereo(osc(saw, note.freq))"), "p");
    assert!(
        prog.ops
            .iter()
            .any(|op| matches!(op, PatchOp::Osc { waveform: 1, .. }))
    );
}

// --- finding 10: delays, names, out, oversample ----------------------------------------

#[test]
fn delay_write_target_must_be_a_delay_read_node() {
    let src = wrap(
        "  node d = delay.read(10ms, 50ms)\n  node o = osc.saw(note.freq)\n  delay.write(dd_typo, o + d * 0.5)\n  delay.write(d, o)\n  out stereo(d)",
    );
    expect_one(&src, "E0203", "`dd_typo`");
    let src = wrap(
        "  node d = delay.read(10ms, 50ms)\n  node o = osc.saw(note.freq)\n  delay.write(o, d * 0.5)\n  delay.write(d, o)\n  out stereo(d)",
    );
    expect_one(&src, "E0238", "`o` is not a `node` bound to `delay.read");
    let src = wrap(
        "  node d = delay.read(10ms, 50ms)\n  delay.write(d * 2, d)\n  delay.write(d, d)\n  out stereo(d)",
    );
    expect_one(&src, "E0238", "expression");
}

#[test]
fn delay_reads_need_exactly_one_write() {
    let src = wrap("  node d = delay.read(10ms, 50ms)\n  out stereo(d)");
    expect_one(&src, "E0239", "delay `d` is read but never written");
    let src = wrap(
        "  node d = delay.read(10ms, 50ms)\n  node o = osc.saw(note.freq)\n  delay.write(d, o)\n  delay.write(d, o * 0.5)\n  out stereo(d)",
    );
    expect_one(&src, "E0240", "delay `d` is written by more than one");
    let prog = clean_program(
        &wrap(
            "  node d = delay.read(10ms, 50ms)\n  node o = osc.saw(note.freq)\n  delay.write(d, o + d * 0.5)\n  out stereo(d)",
        ),
        "p",
    );
    assert_eq!(prog.feedback_edges.len(), 1);
    let (w, r) = prog.feedback_edges[0];
    assert!(matches!(
        prog.ops[w as usize],
        PatchOp::DelayWrite { delay_slot: 0, .. }
    ));
    assert!(matches!(
        prog.ops[r as usize],
        PatchOp::DelayRead { delay_slot: 0, .. }
    ));
}

#[test]
fn duplicate_names_and_second_out_are_errors() {
    let src =
        wrap("  node o = osc.saw(note.freq)\n  node o = osc.sine(note.freq)\n  out stereo(o)");
    expect_one(&src, "E0241", "`o` is already bound");
    let src = wrap("  let amt = 0.2\n  out stereo(osc.saw(note.freq) * amt)");
    expect_one(&src, "E0241", "`amt`");
    let src = wrap("  node o = osc.saw(note.freq)\n  out stereo(o)\n  out stereo(osc.sine(2Hz))");
    expect_one(&src, "E0242", "only have one `out`");
}

#[test]
fn oversample_factor_is_validated() {
    for (stmt, ok) in [
        ("oversample(1)", Some(1)),
        ("oversample(2)", Some(2)),
        ("oversample(4)", Some(4)),
        ("let oversample = 4", Some(4)),
        ("oversample(8)", None),
        ("oversample(3)", None),
        ("oversample(2.5)", None),
        ("oversample(2)\n  oversample(4)", None),
    ] {
        let src = wrap(&format!("  {stmt}\n  out stereo(osc.saw(note.freq))"));
        match ok {
            Some(n) => assert_eq!(clean_program(&src, "p").oversample, n, "{stmt}"),
            None => assert_eq!(
                codes(&src),
                vec!["E0243".to_owned()],
                "{stmt}: {:#?}",
                diags(&src)
            ),
        }
    }
}

// --- finding 2: compile-time slots per instance -----------------------------------------

const INSTANCE_SRC: &str = r#"
patch p(rel: Time = 200ms, det: Float = 7, cut: Freq = 1kHz) : Instrument {
  let rel2 = rel * 2
  node o = osc.saw(note.freq * detune(det))
  node f = filter.svf_lp(o, cut)
  out stereo(f * env.adsr(1ms, 100ms, 70%, rel2))
}
"#;

fn instance(values: &[(&str, f64, DimType)]) -> PatchInstance {
    PatchInstance {
        values: values
            .iter()
            .map(|(k, v, d)| {
                (
                    (*k).to_owned(),
                    PatchInstanceValue {
                        value: *v,
                        dim: *d,
                        file: "song.mz".to_owned(),
                        span: ByteSpan { start: 5, end: 9 },
                    },
                )
            })
            .collect(),
    }
}

fn adsr_release_and_detune(prog: &PatchProgram) -> (f32, f32) {
    let rel = prog
        .ops
        .iter()
        .find_map(|op| match op {
            PatchOp::EnvAdsr { release_s, .. } => Some(*release_s),
            _ => None,
        })
        .unwrap();
    let cents = prog
        .ops
        .iter()
        .find_map(|op| match op {
            PatchOp::DetuneRatio { cents } => Some(*cents),
            _ => None,
        })
        .unwrap();
    (rel, cents)
}

#[test]
fn instance_compile_uses_call_site_values_in_compile_time_slots() {
    let decl = patch_decl(INSTANCE_SRC, "p");
    let consts = BTreeMap::new();
    let assets = BTreeSet::new();
    let ext = PatchExternData::default();

    let mut d = Vec::new();
    let default = compile_patch_with_extern("lib.mz", &decl, &assets, &consts, &ext, &mut d);
    assert!(d.is_empty(), "{d:#?}");
    assert_eq!(adsr_release_and_detune(&default.program), (0.4, 7.0));
    let expected: BTreeSet<String> = ["rel", "det"].iter().map(|s| (*s).to_owned()).collect();
    assert_eq!(default.compile_time_params, expected);
    assert!(default.is_compile_time_param("rel"));
    assert!(!default.is_compile_time_param("cut"));
    // The existing entry point keeps every parameter automatable.
    assert!(default.device_spec.params.iter().all(|p| p.automatable));

    let mut d = Vec::new();
    let inst = compile_patch_instance(
        "lib.mz",
        &decl,
        &assets,
        &consts,
        &ext,
        &instance(&[
            ("rel", 2.0, DimType::Seconds),
            ("det", 30.0, DimType::Scalar),
        ]),
        &mut d,
    );
    assert!(d.is_empty(), "{d:#?}");
    assert_eq!(adsr_release_and_detune(&inst.program), (4.0, 30.0));
    let automatable: Vec<(&str, bool)> = inst
        .device_spec
        .params
        .iter()
        .map(|p| (p.id.as_str(), p.automatable))
        .collect();
    assert_eq!(
        automatable,
        vec![("rel", false), ("det", false), ("cut", true)]
    );
    // Declared defaults are unchanged; the evaluator still supplies runtime values.
    assert!((inst.device_spec.params[0].default_value - 0.2).abs() < 1e-6);

    // Omitted parameters keep their default.
    let mut d = Vec::new();
    let partial = compile_patch_instance(
        "lib.mz",
        &decl,
        &assets,
        &consts,
        &ext,
        &instance(&[("det", -5.0, DimType::Scalar)]),
        &mut d,
    );
    assert!(d.is_empty(), "{d:#?}");
    assert_eq!(adsr_release_and_detune(&partial.program), (0.4, -5.0));
}

#[test]
fn instance_values_are_validated_at_the_call_site() {
    let decl = patch_decl(INSTANCE_SRC, "p");
    let mut d = Vec::new();
    compile_patch_instance(
        "lib.mz",
        &decl,
        &BTreeSet::new(),
        &BTreeMap::new(),
        &PatchExternData::default(),
        &instance(&[
            ("rell", 2.0, DimType::Seconds),
            ("cut", 2.0, DimType::Seconds),
        ]),
        &mut d,
    );
    let got: Vec<(&str, &str)> = d
        .iter()
        .map(|x| (x.code.as_str(), x.file.as_str()))
        .collect();
    assert_eq!(
        got,
        vec![("E0245", "song.mz"), ("E0202", "song.mz")],
        "{d:#?}"
    );
    assert!(
        d[0].message.contains("did you mean `rel`"),
        "{}",
        d[0].message
    );
    assert_eq!(d[0].span, ByteSpan { start: 5, end: 9 });
}

#[test]
fn automating_a_compile_time_parameter_has_a_typed_error() {
    let d =
        automated_compile_time_param_error("song.mz", ByteSpan { start: 1, end: 4 }, "p", "rel");
    assert_eq!(d.code, "E0244");
    assert_eq!(d.file, "song.mz");
    assert!(
        d.message.contains("`rel`") && d.message.contains("`p`"),
        "{}",
        d.message
    );
}

#[test]
fn parameter_defaults_read_declared_defaults_and_do_not_freeze_parameters() {
    let src = "patch q(a: Freq = 1kHz, b: Freq = a * 2) : Instrument {\n  out stereo(filter.svf_lp(osc.saw(note.freq), b))\n}\n";
    let decl = patch_decl(src, "q");
    let mut d = Vec::new();
    let inst = compile_patch_instance(
        "lib.mz",
        &decl,
        &BTreeSet::new(),
        &BTreeMap::new(),
        &PatchExternData::default(),
        &instance(&[("a", 300.0, DimType::Hz)]),
        &mut d,
    );
    assert!(d.is_empty(), "{d:#?}");
    assert!(inst.compile_time_params.is_empty());
    assert!(inst.device_spec.params.iter().all(|p| p.automatable));
    assert_eq!(inst.device_spec.params[1].default_value, 2000.0);
}

// --- the stateful-operator placement rule ----------------------------------------------

#[test]
fn stateful_operators_inline_each_call_site_owns_its_state() {
    let src = "patch p() : Instrument {\n  node a = filter.svf_lp(osc.saw(note.freq), 2kHz) * env.adsr()\n  out stereo(a + osc.sine(5Hz) * osc.sine(5Hz))\n}\n";
    let prog = clean_program(src, "p");
    let sine_slots: Vec<u16> = prog
        .ops
        .iter()
        .filter_map(|op| match op {
            PatchOp::OscSine { state_slot, .. } => Some(*state_slot),
            _ => None,
        })
        .collect();
    assert_eq!(
        sine_slots.len(),
        2,
        "two textual calls lower to two oscillators"
    );
    assert_ne!(
        sine_slots[0], sine_slots[1],
        "each call site has its own state"
    );
    // osc.saw(1) + svf(2) + adsr(4) + 2 sines = 9 distinct state slots.
    assert_eq!(prog.state_f32_slots, 9);

    for (body, code) in [
        ("  let s = osc.saw(note.freq)\n  out stereo(s)", "E0210"),
        (
            "  let e = 0.5 * env.adsr()\n  out stereo(osc.saw(note.freq) * e)",
            "E0210",
        ),
        (
            "  filter.svf_lp(audio.in_l, 1kHz)\n  out stereo(osc.saw(note.freq))",
            "E0210",
        ),
        (
            "  node x = filter.one_pole_lp(delay.read(10ms, 50ms), 1kHz)\n  out stereo(x)",
            "E0210",
        ),
    ] {
        let src = wrap(body);
        assert!(
            codes(&src).contains(&code.to_owned()),
            "{body}: {:#?}",
            diags(&src)
        );
    }
}

// --- every shipped patch compiles ---------------------------------------------------------

fn mz_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .filter_map(Result::ok)
        .map(|e| e.path())
        .collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            mz_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "mz") {
            out.push(p);
        }
    }
}

#[test]
fn every_shipped_patch_compiles_without_diagnostics() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut files = Vec::new();
    for dir in ["std", "packs", "examples"] {
        mz_files(&root.join(dir), &mut files);
    }
    let mut std_patches = 0usize;
    for path in files {
        let src = std::fs::read_to_string(&path).unwrap();
        let file = path.to_string_lossy().to_string();
        let a = QueryDb::check_source_once(&file, &src);
        let spans: Vec<(String, ByteSpan)> = a
            .ast
            .items
            .iter()
            .filter_map(|it| match it {
                Item::Patch(p) => Some((p.name.name.clone(), p.span)),
                _ => None,
            })
            .collect();
        for (name, span) in &spans {
            let inside: Vec<&Diagnostic> = a
                .diagnostics
                .iter()
                .filter(|d| d.span.start >= span.start && d.span.end <= span.end)
                .collect();
            assert!(inside.is_empty(), "patch `{name}` in {file}: {inside:#?}");
            assert!(
                a.patches.contains_key(name),
                "patch `{name}` in {file} not lowered"
            );
        }
        // A declaration the parser dropped would otherwise go unchecked.
        let declared = src.lines().filter(|l| l.starts_with("patch ")).count();
        assert_eq!(spans.len(), declared, "patches parsed in {file}");
        if path.starts_with(root.join("std")) {
            std_patches += declared;
        }
    }
    assert!(std_patches > 0, "no std patches were checked");
}

#[test]
fn synced_lfo_takes_a_positive_score_period() {
    let src = wrap(r#"  out stereo(lfo.sync(1.75beats, wave = "sine", phase = 0.23))"#);
    assert!(diags(&src).is_empty(), "{:?}", diags(&src));
    expect_one(&wrap("  out stereo(lfo.sync(0beats))"), "E0246", "`period`");
}
