//! The evaluator fails closed: undefined names, unknown functions and devices,
//! wrong arguments, out-of-range indexing, missing fields and arithmetic domain
//! errors are typed errors with a source span, never plausible values.
#![allow(non_snake_case)]

use muz_score::eval::{ClosureBody, DimHint, EvalError, EvalErrorKind, Evaluator, Value};
use muz_score::perf_meta::PerformModifier;
use muz_score::{CompiledWorkspace, compile_source_str, compile_target};
use muz_syntax::Item;
use muz_types::{Diagnostic, DiagnosticSeverity, StrumDirection};
use std::collections::BTreeMap;
use std::path::PathBuf;

const HEAD: &str = "piece strict\nmeter 4/4\ntempo 120bpm\nkey C major\nform a:2\n";
const PART: &str = "part p in a {\n  score { | c4:q d4:q e4:q f4:q | g4:w | }\n}\n";

/// Evaluates the `fn` and `let` items of `src` in order, as one module, and
/// returns the value of the last `let` with the evaluator's structured error.
fn eval_src(src: &str) -> (Result<Value, String>, Option<EvalError>) {
    let parsed = muz_syntax::parse("probe.mz", src);
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let mut eval = Evaluator::new(PathBuf::from("."));
    eval.current_module = "probe.mz".to_owned();
    for item in &parsed.file.items {
        if let Item::Fn(fd) = item {
            let body = ClosureBody::Block {
                stmts: fd.body.clone(),
                tail: fd.tail.clone(),
            };
            let closure = Value::function(
                fd.params.clone(),
                body,
                "probe.mz".to_owned(),
                fd.return_ty.clone(),
            );
            eval.module_env_mut("probe.mz")
                .insert(fd.name.name.clone(), closure);
        }
    }
    let mut last = Ok(Value::Null);
    for item in &parsed.file.items {
        if let Item::Let(ld) = item {
            last = eval.eval_expr(&ld.value, &BTreeMap::new());
            match &last {
                Ok(v) => {
                    eval.module_env_mut("probe.mz")
                        .insert(ld.name.name.clone(), v.clone());
                }
                Err(_) => break,
            }
        }
    }
    let error = if last.is_err() {
        eval.take_error()
    } else {
        None
    };
    (last, error)
}

fn value(src: &str) -> Value {
    let (result, _) = eval_src(src);
    result.unwrap_or_else(|e| panic!("`{src}` should evaluate: {e}"))
}

fn number(src: &str) -> f64 {
    match value(src) {
        Value::Num { value, .. } => value,
        other => panic!("`{src}` should be a number, got {other:?}"),
    }
}

fn is_true(src: &str) -> bool {
    matches!(value(src), Value::Bool(true))
}

/// The structured error of `src`, plus the source text its span covers.
fn failure(src: &str) -> (EvalError, String) {
    let (result, error) = eval_src(src);
    assert!(result.is_err(), "`{src}` should fail, got {result:?}");
    let error = error.expect("a failed evaluation leaves a structured error");
    assert_eq!(result.unwrap_err(), error.message);
    let span = error.span.expect("the failing expression has a span");
    let text = src[span.start as usize..span.end as usize].to_owned();
    (error, text)
}

fn kind(src: &str) -> EvalErrorKind {
    failure(src).0.kind
}

fn compile(body: &str) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
    compile_source_str("strict.mz", &format!("{HEAD}{body}"))
}

fn compile_errors(body: &str) -> Vec<Diagnostic> {
    match compile(body) {
        Ok(_) => panic!("should not compile:\n{body}"),
        Err(errors) => {
            assert!(
                errors
                    .iter()
                    .all(|d| d.severity == DiagnosticSeverity::Error)
            );
            errors
        }
    }
}

fn messages(errors: &[Diagnostic]) -> String {
    errors
        .iter()
        .map(|d| format!("{} {}", d.code, d.message))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn an_undefined_name_is_an_error_with_candidates_and_a_span() {
    let (error, text) = failure("let cutoff = 400\nlet probe = [1, cutof + 1]");
    assert_eq!(
        text, "cutof",
        "the span is the innermost failing expression"
    );
    assert_eq!(error.code().map(|c| c.as_str()), Some("E0320"));
    assert_eq!(error.file, "probe.mz");
    assert_eq!(error.entry_span, error.span);
    assert_eq!(
        error.kind,
        EvalErrorKind::UndefinedName {
            name: "cutof".to_owned(),
            candidates: vec!["cutoff".to_owned()],
        }
    );
    assert_eq!(
        error.message,
        "undefined name `cutof`; did you mean `cutoff`?"
    );

    // Words that are only symbols in an argument position are not values elsewhere.
    for word in ["PolyLegato", "Mono", "up", "down", "smooth"] {
        assert!(
            matches!(
                kind(&format!("let probe = {word}")),
                EvalErrorKind::UndefinedName { .. }
            ),
            "{word}"
        );
    }
    // Bound constants and `null` are still values.
    assert!(is_true("let probe = tau > pi"));
    assert!(matches!(value("let probe = null"), Value::Null));
}

#[test]
fn a_check_on_an_undefined_name_or_unknown_predicate_no_longer_passes() {
    for check in [
        "check undefined_thing",
        "check monophnic(p)",
        "check disjont(p, p)",
    ] {
        let errors = compile_errors(&format!(
            "{PART}track t = p -> synth.studio() -> master\n{check}\n"
        ));
        let text = messages(&errors);
        assert!(
            text.contains("undefined name") || text.contains("unknown function"),
            "{check}: {text}"
        );
    }
    let text = messages(&compile_errors(&format!(
        "{PART}let amount = frobnicate(3)\ntrack t = p -> synth.studio(gain_db = amount) -> master\n"
    )));
    assert!(text.contains("unknown function `frobnicate`"), "{text}");
}

#[test]
fn an_unknown_function_is_an_error_with_candidates() {
    let (error, text) = failure("let probe = 1 + clmp(3, 0, 2)");
    assert_eq!(text, "clmp(3, 0, 2)");
    assert_eq!(error.code().map(|c| c.as_str()), Some("E0321"));
    let EvalErrorKind::UnknownFunction { name, candidates } = &error.kind else {
        panic!("{:?}", error.kind);
    };
    assert_eq!(name, "clmp");
    assert_eq!(candidates[0], "clamp", "nearest first");
    assert!(
        candidates.len() <= 3,
        "at most three candidates: {candidates:?}"
    );
    // A misspelled effect or instrument is not a silent pass-through device.
    for call in [
        "reverbb(mix = 100%)",
        "wobble(depth = 3)",
        "mystery_synth(foo = 2)",
    ] {
        assert!(
            matches!(
                kind(&format!("let probe = {call}")),
                EvalErrorKind::UnknownFunction { .. }
            ),
            "{call}"
        );
    }
    assert_eq!(
        kind("let probe = reverbb(mix = 100%)").candidates()[0],
        "reverb"
    );
    // A method that does not exist names the receiver kind.
    assert!(matches!(
        kind("let probe = \"abc\".shout()"),
        EvalErrorKind::UnknownMethod {
            receiver: "string",
            ..
        }
    ));
    assert!(matches!(
        kind("let probe = note(c4, 1beats).transpos(2)"),
        EvalErrorKind::UnknownMethod {
            receiver: "pattern",
            ..
        }
    ));
    // Calling a value that is not a function.
    assert_eq!(
        kind("let x = 3\nlet probe = x(1)"),
        EvalErrorKind::NotCallable {
            name: "x".to_owned(),
            found: "number",
        }
    );
    // An instrument function sharing its name with a part used to render
    // silence; declaring both names is now an error.
    let text = messages(&compile_errors(
        "fn x(level) = synth.studio(gain_db = level)\npart x in a {\n  score { | c4:w | c4:w | }\n}\n\
         track t = x -> x(-3dB) -> master\n",
    ));
    assert!(
        text.contains("E0367 `x` is declared as a `fn` here and as a `part`"),
        "{text}"
    );
}

#[test]
fn unknown_devices_are_errors() {
    assert_eq!(
        kind("let probe = fx(\"fx.filter\", {})"),
        EvalErrorKind::UnknownDevice {
            type_id: "fx.filter".to_owned(),
            candidates: vec!["fx.limiter".to_owned()],
        }
    );
    let (error, text) = failure("let probe = [fx.revreb(mix = 1.0)]");
    assert_eq!(text, "fx.revreb(mix = 1.0)");
    assert_eq!(error.code().map(|c| c.as_str()), Some("E0340"));
    assert_eq!(
        error.kind,
        EvalErrorKind::UnknownDevice {
            type_id: "fx.revreb".to_owned(),
            candidates: vec!["fx.reverb".to_owned()],
        }
    );
    assert!(matches!(
        kind("let probe = synth.nonexistent(foo = 2)"),
        EvalErrorKind::UnknownDevice { .. }
    ));
    // A device name without its call parentheses is not a value.
    let message = failure("let probe = synth.studio").0.message;
    assert_eq!(
        message,
        "undefined name `synth.studio`; did you mean `synth.studio()`?"
    );
    // Known devices still build, by id and by surface name.
    for ok in [
        "fx(\"fx.hp\", { cutoff_hz: 80Hz })",
        "fx(\"hp\", { cutoff: 80Hz })",
        "reverb(mix = 20%)",
    ] {
        assert!(
            matches!(value(&format!("let probe = {ok}")), Value::Device(_)),
            "{ok}"
        );
    }
}

#[test]
fn device_arguments_are_checked() {
    assert_eq!(
        kind("let probe = fx(\"fx.hp\", { frequency: 80Hz })"),
        EvalErrorKind::UnknownDeviceParameter {
            device: "fx.hp".to_owned(),
            name: "frequency".to_owned(),
            valid: vec!["cutoff_hz".to_owned(), "q".to_owned()],
        }
    );
    assert!(matches!(
        kind("let probe = fx.hp(80Hz, 0.7, 3)"),
        EvalErrorKind::TooManyArguments {
            max: 2,
            found: 3,
            ..
        }
    ));
    assert!(matches!(
        kind("let probe = fx.hp([80])"),
        EvalErrorKind::ArgumentType { found: "list", .. }
    ));
    assert!(matches!(
        kind("let probe = fx(\"fx.hp\", { q: 1 }, q = 2)"),
        EvalErrorKind::DuplicateArgument { .. }
    ));
}

#[test]
fn function_calls_reject_unknown_surplus_duplicated_and_missing_arguments() {
    let f = "fn shape(freq, q = 1.5) = freq * q\n";
    assert_eq!(number(&format!("{f}let probe = shape(2, q = 3)")), 6.0);
    assert_eq!(number(&format!("{f}let probe = shape(freq = 2)")), 3.0);

    let (error, text) = failure(&format!("{f}let probe = shape(frequency = 2000)"));
    assert_eq!(text, "shape(frequency = 2000)");
    assert_eq!(error.code().map(|c| c.as_str()), Some("E0323"));
    assert_eq!(
        error.kind,
        EvalErrorKind::UnknownArgument {
            callee: "shape".to_owned(),
            name: "frequency".to_owned(),
            accepted: vec!["freq".to_owned(), "q".to_owned()],
        }
    );
    assert_eq!(
        kind(&format!("{f}let probe = shape(1, 2, 3)")),
        EvalErrorKind::TooManyArguments {
            callee: "shape".to_owned(),
            max: 2,
            found: 3,
        }
    );
    assert_eq!(
        kind(&format!("{f}let probe = shape(1, freq = 2)")),
        EvalErrorKind::DuplicateArgument {
            callee: "shape".to_owned(),
            name: "freq".to_owned(),
        }
    );
    assert!(matches!(
        kind(&format!("{f}let probe = shape(1, q = 2, q = 3)")),
        EvalErrorKind::DuplicateArgument { .. }
    ));
    assert_eq!(
        kind(&format!("{f}let probe = shape(q = 2)")),
        EvalErrorKind::MissingArgument {
            callee: "shape".to_owned(),
            name: "freq".to_owned(),
        }
    );
    // Builtins pass `(item, index)` to callbacks that may take only `item`.
    assert!(is_true("let probe = map([1, 2], fn(x) => x * 2) == [2, 4]"));
    assert!(is_true("let probe = map([5, 5], fn(x, i) => i) == [0, 1]"));
}

#[test]
fn builtin_calls_are_checked_against_their_signatures() {
    assert_eq!(
        kind("let probe = humanize(tiem = 5ms)"),
        EvalErrorKind::UnknownArgument {
            callee: "humanize".to_owned(),
            name: "tiem".to_owned(),
            accepted: [
                "timing", "time", "velocity", "vel", "seed", "except", "only"
            ]
            .map(str::to_owned)
            .to_vec(),
        }
    );
    assert!(matches!(
        value("let probe = humanize(time = 5ms, vel = 8%)"),
        Value::Modifier(_)
    ));
    assert!(matches!(
        kind("let probe = sqrt(4, 2)"),
        EvalErrorKind::TooManyArguments {
            max: 1,
            found: 2,
            ..
        }
    ));
    assert!(matches!(
        kind("let probe = note(c4, 1beats, dur = 2beats)"),
        EvalErrorKind::DuplicateArgument { .. }
    ));
    assert!(matches!(
        kind("let probe = fold([1, 2], 0)"),
        EvalErrorKind::MissingArgument { .. }
    ));
    // Mapping or measuring something that is not a collection is not an empty result.
    assert!(matches!(
        kind("let probe = map(null, fn(x) => x)"),
        EvalErrorKind::ArgumentType { found: "null", .. }
    ));
    assert!(matches!(
        kind("let probe = len(null)"),
        EvalErrorKind::ArgumentType { found: "null", .. }
    ));
    assert!(matches!(
        kind("let probe = notes(\"not_a_part\")"),
        EvalErrorKind::ArgumentType {
            expected: "a pattern",
            found: "string",
            ..
        }
    ));
    assert!(matches!(
        kind("let probe = seq([note(c4, 1beats), 3])"),
        EvalErrorKind::ArgumentType {
            expected: "a pattern",
            found: "number",
            ..
        }
    ));
    assert!(matches!(
        kind("let probe = note(c4, 1beats).with(3)"),
        EvalErrorKind::ArgumentType {
            expected: "a modifier",
            ..
        }
    ));
    assert!(matches!(
        kind("let probe = curve([[0, 1]], \"wobbly\")"),
        EvalErrorKind::ArgumentType { .. }
    ));
    // `null` stands for "not given" on an optional parameter.
    assert_eq!(number("let probe = len(notes(note(c4, null)))"), 1.0);
    // Every row of the signature table has an implementation.
    assert_eq!(number("let probe = sum([1, 2, 3.5])"), 6.5);
    assert!(is_true(
        "let probe = join([\"a\", 2, \"c\"], \"-\") == \"a-2-c\""
    ));
}

#[test]
fn symbol_words_are_read_from_the_syntax_not_from_bindings() {
    // A user function named `up` must not change the strum direction.
    let src = "fn up(x) = x\nfn down(x) = x\nlet probe = strum(up 4ms)";
    match value(src) {
        Value::Modifier(PerformModifier::Strum { direction, step_s }) => {
            assert_eq!(direction, StrumDirection::Up);
            assert!((step_s - 0.004).abs() < 1e-9);
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        value("let probe = strum(down, 9ms)"),
        Value::Modifier(PerformModifier::Strum {
            direction: StrumDirection::Down,
            ..
        })
    ));
    // A direction that is neither word is rejected, not read as `down`.
    assert!(matches!(
        kind("let probe = strum(\"sideways\", 4ms)"),
        EvalErrorKind::ArgumentType { .. }
    ));
    match value("let probe = synth.studio(voice_mode = PolyLegato)") {
        Value::Device(d) => assert!(d.voice_mode.is_some()),
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        value("let probe = curve([[0, 0], [1, 1]], smooth)"),
        Value::Curve(_)
    ));
    // The word is a symbol only in its own position.
    assert!(matches!(
        kind("let probe = note(up, 1beats)"),
        EvalErrorKind::UndefinedName { .. }
    ));
}

#[test]
fn indexing_out_of_range_and_missing_fields_are_errors() {
    let (error, text) = failure("let probe = filter([1, 2], fn(x) => x > 5)[0]");
    assert_eq!(text, "filter([1, 2], fn(x) => x > 5)[0]");
    assert_eq!(error.code().map(|c| c.as_str()), Some("E0329"));
    assert_eq!(
        error.kind,
        EvalErrorKind::IndexOutOfRange { index: 0, len: 0 }
    );
    assert_eq!(
        kind("let probe = [1, 2][7]"),
        EvalErrorKind::IndexOutOfRange { index: 7, len: 2 }
    );
    assert_eq!(
        kind("let probe = [1, 2][-3]"),
        EvalErrorKind::IndexOutOfRange { index: -3, len: 2 }
    );
    assert_eq!(
        kind("let probe = \"ab\"[2]"),
        EvalErrorKind::IndexOutOfRange { index: 2, len: 2 }
    );
    assert_eq!(number("let probe = [1, 2, 3][-1]"), 3.0);
    // A slice's bounds are positions too; `take` is the lenient form.
    assert_eq!(
        kind("let probe = [1, 2, 3][1..9]"),
        EvalErrorKind::IndexOutOfRange { index: 9, len: 3 }
    );
    assert!(is_true("let probe = [1, 2, 3][1..3] == [2, 3]"));
    assert!(is_true("let probe = take([1, 2, 3], 9) == [1, 2, 3]"));

    assert_eq!(
        kind("let probe = { at: 1, dur: 2 }.pitch"),
        EvalErrorKind::MissingField {
            field: "pitch".to_owned(),
            available: vec!["at".to_owned(), "dur".to_owned()],
        }
    );
    assert!(matches!(
        kind("let probe = { a: 1 }[\"b\"]"),
        EvalErrorKind::MissingField { .. }
    ));
    assert_eq!(
        kind("let x = 3\nlet probe = x.at"),
        EvalErrorKind::NoFields {
            field: "at".to_owned(),
            found: "number",
        }
    );
    assert_eq!(
        kind("let probe = null.at"),
        EvalErrorKind::NoFields {
            field: "at".to_owned(),
            found: "null",
        }
    );
    assert_eq!(
        kind("let probe = 3[0]"),
        EvalErrorKind::NotIndexable {
            found: "number",
            index: "number",
        }
    );

    // `get` and `has` are the lenient forms, for records and lists.
    assert_eq!(number("let probe = get([1, 2], 5, 9)"), 9.0);
    assert_eq!(number("let probe = get([1, 2], 1, 9)"), 2.0);
    assert_eq!(number("let probe = get({ a: 1 }, \"b\", 2)"), 2.0);
    assert!(matches!(
        value("let probe = get({ a: 1 }, \"b\")"),
        Value::Null
    ));
    assert!(is_true(
        "let probe = has([1], 0) && !has([1], 1) && has({ a: 1 }, \"a\")"
    ));
    // A field that holds `null` is present.
    assert!(matches!(value("let probe = { a: null }.a"), Value::Null));
}

#[test]
fn arithmetic_domain_errors_are_errors_not_zero_and_not_a_panic() {
    let (error, text) = failure("let probe = [1 / 0]");
    assert_eq!(text, "1 / 0");
    assert_eq!(error.code().map(|c| c.as_str()), Some("E0334"));
    assert_eq!(error.message, "division by zero");
    assert_eq!(
        kind("let probe = 5 % 0"),
        EvalErrorKind::DivisionByZero { op: "modulo" }
    );
    assert_eq!(
        kind("let probe = mod(5, 0)"),
        EvalErrorKind::DivisionByZero { op: "modulo" }
    );
    assert_eq!(
        kind("let probe = sqrt(-1)"),
        EvalErrorKind::MathDomain {
            function: "sqrt",
            value: -1.0,
        }
    );
    assert_eq!(
        kind("let probe = log(0)"),
        EvalErrorKind::MathDomain {
            function: "log",
            value: 0.0,
        }
    );
    assert!(matches!(
        kind("let probe = log2(-4)"),
        EvalErrorKind::MathDomain {
            function: "log2",
            ..
        }
    ));
    assert!(matches!(
        kind("let probe = range(0, 4, 0)"),
        EvalErrorKind::MathDomain { .. }
    ));

    // `clamp` with crossed bounds used to panic the evaluator.
    let (error, text) = failure("let length = 0.1\nlet probe = clamp(0.2, 0.05, 0.4 * length)");
    assert_eq!(text, "clamp(0.2, 0.05, 0.4 * length)");
    assert_eq!(error.code().map(|c| c.as_str()), Some("E0336"));
    assert!(matches!(error.kind, EvalErrorKind::ClampBounds { lo, .. } if lo == 0.05));
    assert_eq!(number("let probe = clamp(7, 0, 5)"), 5.0);

    // Operands that are not numbers are not read as zero.
    assert_eq!(
        kind("let probe = null + 1"),
        EvalErrorKind::OperandType {
            op: "+",
            lhs: "null",
            rhs: Some("number"),
        }
    );
    assert!(matches!(
        kind("let probe = [1] * 2"),
        EvalErrorKind::OperandType { op: "*", .. }
    ));
    assert!(matches!(
        kind("let probe = \"a\" < 3"),
        EvalErrorKind::OperandType { op: "<", .. }
    ));
    assert!(matches!(
        kind("let probe = -\"a\""),
        EvalErrorKind::OperandType {
            op: "-",
            rhs: None,
            ..
        }
    ));
    assert!(is_true("let probe = \"a\" < \"b\""));
    assert!(is_true("let probe = \"n=\" + 3 == \"n=3\""));
}

#[test]
fn min_and_max_keep_the_dimension_of_their_arguments() {
    match value("let probe = min(0.5beats, 0.6beats) * 0.9") {
        Value::Num { value, dim, .. } => {
            assert_eq!(dim, DimHint::Ticks);
            assert!((value - 0.45 * 960_000.0).abs() < 1e-6);
        }
        other => panic!("{other:?}"),
    }
    assert!(
        matches!(value("let probe = max(-6dB, -3dB, -9dB)"), Value::Num { value, dim: DimHint::Db, .. } if value == -3.0)
    );
    // The helper from the friction report: the static dimension check accepts it too.
    let ws = compile(&format!(
        "{PART}let long = min(0.5beats, 0.6beats) * 0.9\nlet gap = 2beats - long\n\
         check gap == 1.55beats\ntrack t = p -> synth.studio() -> master\n"
    ))
    .unwrap_or_else(|e| panic!("{}", messages(&e)));
    assert!(ws.check_assertions.iter().all(|c| c.passed));
    // Mixing real dimensions is still rejected statically.
    let text = messages(&compile_errors(&format!(
        "{PART}let bad = min(1beats, 2beats) + 3Hz\ntrack t = p -> synth.studio() -> master\n"
    )));
    assert!(text.contains("E0201"), "{text}");
}

#[test]
fn group_by_returns_groups_in_first_seen_order() {
    assert!(is_true(
        "let probe = group_by([3, 1, 4, 1, 3, 9], fn(x) => x) == [[3, 3], [1, 1], [4], [9]]"
    ));
    assert!(is_true(
        "let groups = group_by([{ at: 2, p: 1 }, { at: 0, p: 2 }, { at: 2, p: 3 }], fn(n) => n.at)\n\
         let probe = map(sort_by(groups, fn(g) => g[0].at), fn(g) => len(g)) == [1, 2]"
    ));
    assert!(matches!(
        value("let probe = index_by([{ id: \"a\" }], fn(r) => r.id)"),
        Value::Record(_)
    ));
}

#[test]
fn routing_names_resolve_forward_and_across_declarations() {
    // `drums`, `duck_bus` and `lead` are used before they are declared; `drums.kick`
    // is a kit pad path; `master` needs no declaration.
    let ws = compile(
        "bus duck_bus = [fx.comp(threshold_db = -18dB, sidechain = drums.kick)] -> master\n\
         let ducker = fx.comp(sidechain = lead @ -6dB)\n\
         part lead in a {\n  score { | c4:w | d4:w | }\n}\n\
         part beat in a {\n  drums {\n    | kick: x . . . x . . . |\n  }\n}\n\
         track lead = lead -> synth.studio() -> duck_bus\n\
         track pad = lead -> synth.studio() -> [ducker] -> master\n\
         track drums = beat -> kit({ kick: synth.studio() }) -> master\n",
    )
    .unwrap_or_else(|e| panic!("{}", messages(&e)));
    let sidechains = ws.topology.edges.iter().filter(|e| e.is_sidechain).count();
    assert_eq!(sidechains, 2);

    // A name that is not declared anywhere is not a routing name.
    let errors = compile_errors(&format!(
        "{PART}track t = p -> synth.studio() -> [fx.comp(sidechain = nonexistent_kick)] -> master\n"
    ));
    let text = messages(&errors);
    assert!(text.contains("undefined name `nonexistent_kick`"), "{text}");
    // A field of something that is not a routing name is not a path either.
    assert!(matches!(
        kind("let label = \"drums\"\nlet probe = label.kick"),
        EvalErrorKind::NoFields {
            found: "string",
            ..
        }
    ));
}

#[test]
fn patch_constructors_reject_unknown_and_surplus_arguments() {
    let patch = "patch tone(cutoff: Freq = 640Hz, drive: Ratio = 20%) : Instrument {\n  \
                 node o = osc.saw(note.freq)\n  node f = filter.svf_lp(o, cutoff)\n  \
                 out stereo(f * (1.0 + drive) * env.adsr(1ms, 120ms, 50%, 40ms))\n}\n";
    let piece = |call: &str| format!("{patch}{PART}track t = p -> {call} -> master\n");
    let ws = compile(&piece("tone(cutoff = 900Hz, voice_mode = Mono)"))
        .unwrap_or_else(|e| panic!("{}", messages(&e)));
    assert!(
        ws.topology
            .devices
            .iter()
            .any(|d| d.param_values.iter().any(|(_, v)| *v == 900.0))
    );

    let text = messages(&compile_errors(&piece("tone(cutof = 600Hz)")));
    assert!(
        text.contains("unknown argument `cutof` for `tone`"),
        "{text}"
    );
    assert!(
        text.contains("cutoff"),
        "the accepted names are listed: {text}"
    );
    let text = messages(&compile_errors(&piece("tone(600Hz, 30%, 4)")));
    assert!(
        text.contains("`tone` takes at most 2 positional arguments, found 3"),
        "{text}"
    );
    let text = messages(&compile_errors(&piece("tone(600Hz, cutoff = 700Hz)")));
    assert!(
        text.contains("argument `cutoff` of `tone` is given more than once"),
        "{text}"
    );
    let text = messages(&compile_errors(&piece("tone(voice_mode = Sideways)")));
    assert!(text.contains("undefined name `Sideways`"), "{text}");
}

#[test]
fn std_mix_helpers_reject_unknown_named_arguments() {
    let tmp = tempfile::tempdir().unwrap();
    let write = |name: &str, insert: &str| {
        let path = tmp.path().join(name);
        let src = format!(
            "{HEAD}use \"std/mix.mz\" as mix\n{PART}bus bus_a = [mix.gain(0dB)] -> master\n\
             track t = p -> synth.studio() -> [{insert}] -> bus_a\n"
        );
        std::fs::write(&path, &src).unwrap();
        (path, src)
    };
    let (good, _) = write("good.mz", "mix.dyn_eq(freq = 2000Hz, key = bus_a)");
    compile_target(&good).unwrap_or_else(|e| panic!("{}", messages(&e)));

    let (bad, src) = write(
        "bad.mz",
        "mix.dyn_eq(frequency = 2000Hz, sidechain = \"bus_a\")",
    );
    let errors = compile_target(&bad).expect_err("unknown named arguments must not compile");
    let text = messages(&errors);
    assert!(
        text.contains("unknown argument `frequency` for `mix.dyn_eq`"),
        "{text}"
    );
    assert!(
        text.contains("freq"),
        "the accepted names are listed: {text}"
    );
    let d = &errors[0];
    assert!(d.file.ends_with("bad.mz"));
    assert!(src[d.span.start as usize..d.span.end as usize].contains("mix.dyn_eq"));

    let (bad_fx, _) = write("bad_fx.mz", "fx(\"fx.filter\", { cutoff_hz: 400Hz })");
    let text = messages(&compile_target(&bad_fx).expect_err("unregistered fx id"));
    assert!(text.contains("unknown device `fx.filter`"), "{text}");
}

#[test]
fn automation_right_hand_sides_fail_closed() {
    let piece = |automate: &str| {
        format!(
            "{PART}track t = p -> synth.studio() -> [fx(\"fx.gain\", {{ id: \"g\", gain_db: 0dB }})] -> master\n{automate}\n"
        )
    };
    let ws = compile(&piece(
        "automate t.g.gain_db = curve([[0, 0.0], [4, -12.0]])",
    ))
    .unwrap_or_else(|e| panic!("{}", messages(&e)));
    assert_eq!(ws.topology.automations.len(), 1);

    // A misspelled curve function used to register no automation at all.
    let src = piece("automate t.g.gain_db = no_such_function([[0, 0.0], [4, -12.0]])");
    let errors = compile_errors(&src);
    assert_eq!(errors.len(), 1, "{}", messages(&errors));
    assert_eq!(errors[0].code, "E0321");
    assert!(
        errors[0]
            .message
            .contains("unknown function `no_such_function`")
    );
    let full = format!("{HEAD}{src}");
    assert_eq!(
        &full[errors[0].span.start as usize..errors[0].span.end as usize],
        "no_such_function([[0, 0.0], [4, -12.0]])"
    );

    // An empty curve used to drive the parameter to 0.
    let errors = compile_errors(&piece("automate t.g.gain_db = curve([])"));
    assert_eq!(errors[0].code, "E0339", "{}", messages(&errors));
    // Something that is not a curve.
    let errors = compile_errors(&piece("automate t.g.gain_db = [[0, 0.0], [4, -12.0]]"));
    assert_eq!(errors[0].code, "E0338", "{}", messages(&errors));
    assert!(errors[0].message.contains("expects a curve, found list"));
    // A ramp endpoint that cannot be evaluated no longer falls back to a default level.
    let errors = compile_errors(&piece(
        "automate t.g.gain_db in a [bars 1..2]: quiet_db -> 0dB smooth",
    ));
    assert_eq!(errors[0].code, "E0320", "{}", messages(&errors));
    assert!(errors[0].message.contains("undefined name `quiet_db`"));
}

#[test]
fn library_code_can_warn_fail_randomise_and_format() {
    // `warn` is reported at the caller's own source, once, and does not stop compilation.
    let body = format!(
        "fn guarded(x) {{\n  let note = if x > 1 {{ warn(format(\"x is {{}} but at most 1 fits\", x)) }} else {{ null }}\n  x\n}}\n\
         let value = guarded(3)\n{PART}track t = p -> synth.studio() -> master\n"
    );
    let ws = compile(&body).unwrap_or_else(|e| panic!("{}", messages(&e)));
    let user: Vec<&Diagnostic> = ws.warnings.iter().filter(|d| d.code == "W0303").collect();
    assert_eq!(user.len(), 1, "{:?}", ws.warnings);
    assert_eq!(user[0].severity, DiagnosticSeverity::Warning);
    assert_eq!(user[0].message, "x is 3 but at most 1 fits");
    let full = format!("{HEAD}{body}");
    assert_eq!(
        &full[user[0].span.start as usize..user[0].span.end as usize],
        "guarded(3)"
    );

    // `fail` stops with the message.
    let (error, text) = failure(
        "fn need(x) = if x > 0 { x } else { fail(\"x must be positive\") }\nlet probe = need(-1)",
    );
    assert_eq!(error.code().map(|c| c.as_str()), Some("E0337"));
    assert_eq!(error.message, "x must be positive");
    assert_eq!(text, "fail(\"x must be positive\")");

    // `rand` is a pure, seeded hash: the same keys give the same value in [0, 1).
    assert!(is_true(
        "let probe = rand(7, \"hat\", 3) == rand(7, \"hat\", 3)"
    ));
    assert!(is_true(
        "let probe = rand(7, \"hat\", 3) != rand(7, \"hat\", 4)"
    ));
    assert!(is_true("let probe = rand(7) != rand(8)"));
    let draws = value("let probe = map(range(200), fn(i) => rand(42, i))");
    let Value::List(draws) = draws else {
        panic!("list")
    };
    let draws: Vec<f64> = draws.iter().filter_map(Value::as_f64).collect();
    assert!(draws.iter().all(|v| (0.0..1.0).contains(v)));
    let mean = draws.iter().sum::<f64>() / draws.len() as f64;
    assert!((mean - 0.5).abs() < 0.08, "mean {mean}");
    // The value is fixed across runs and platforms.
    assert_eq!(number("let probe = rand(1, \"a\")"), RAND_1_A);
    assert!(matches!(
        kind("let probe = rand()"),
        EvalErrorKind::MissingArgument { .. }
    ));

    assert!(is_true(
        "let probe = format(\"{} of {:.2} {{ok}}\", 3, 0.5) == \"3 of 0.50 {ok}\""
    ));
    assert!(matches!(
        kind("let probe = format(\"{} {}\", 1)"),
        EvalErrorKind::MissingArgument { .. }
    ));
    assert!(matches!(
        kind("let probe = format(\"{}\", 1, 2)"),
        EvalErrorKind::TooManyArguments { .. }
    ));
}

/// `rand(1, "a")`, pinned so the generator cannot drift.
const RAND_1_A: f64 = 0.44966375389826063;

#[test]
fn sing_warns_when_syllables_and_notes_differ() {
    let tmp = tempfile::tempdir().unwrap();
    let piece = |name: &str, syllables: &str| {
        let path = tmp.path().join(name);
        let src = format!(
            "{HEAD}use \"std/vocals.mz\" as vox\n\
             let mel = seq([note(c4, 1beats), note(d4, 1beats), note(e4, 1beats)])\n\
             part v = vox.sing(mel, {syllables})\ntrack t = v -> synth.studio() -> master\n"
        );
        std::fs::write(&path, &src).unwrap();
        (
            compile_target(&path).unwrap_or_else(|e| panic!("{}", messages(&e))),
            src,
        )
    };
    let sung = |ws: &CompiledWorkspace| -> Vec<String> {
        ws.warnings
            .iter()
            .filter(|d| d.code == "W0303")
            .map(|d| d.message.clone())
            .collect()
    };

    let (ws, _) = piece("match.mz", "[\"la\", \"~\", \"di\"]");
    assert!(sung(&ws).is_empty(), "{:?}", ws.warnings);

    let (ws, src) = piece("short.mz", "[\"la\"]");
    let found = sung(&ws);
    assert_eq!(found.len(), 1, "{:?}", ws.warnings);
    assert!(found[0].contains("3 notes but 1 syllables"), "{}", found[0]);
    assert!(found[0].contains("melismas"), "{}", found[0]);
    let d = ws.warnings.iter().find(|d| d.code == "W0303").unwrap();
    assert!(
        d.file.ends_with("short.mz"),
        "reported in the caller's file: {}",
        d.file
    );
    assert_eq!(
        &src[d.span.start as usize..d.span.end as usize],
        "vox.sing(mel, [\"la\"])"
    );

    let (ws, _) = piece("long.mz", "[\"a\", \"b\", \"c\", \"d\", \"e\"]");
    let found = sung(&ws);
    assert_eq!(found.len(), 1, "{:?}", ws.warnings);
    assert!(found[0].contains("3 notes but 5 syllables"), "{}", found[0]);
    assert!(found[0].contains("dropped"), "{}", found[0]);
}

#[test]
fn an_error_inside_an_imported_function_points_at_both_files() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("lib.mz"), "fn first(xs) = xs[0]\n").unwrap();
    let path = tmp.path().join("piece.mz");
    let src = format!(
        "{HEAD}use \"./lib.mz\" as lib\n{PART}track t = p -> synth.studio() -> [fx(\"fx.gain\", {{ id: \"g\" }})] -> master\n\
         automate t.g.gain_db = curve([[0, lib.first([])], [4, -6]])\n"
    );
    std::fs::write(&path, &src).unwrap();
    let errors = compile_target(&path).expect_err("index out of range");
    assert_eq!(errors.len(), 1, "{}", messages(&errors));
    let d = &errors[0];
    assert_eq!(d.code, "E0329");
    // The span is the call in the piece; the message names the library file.
    assert!(d.file.ends_with("piece.mz"), "{}", d.file);
    assert_eq!(
        &src[d.span.start as usize..d.span.end as usize],
        "lib.first([])"
    );
    assert!(
        d.message.contains("index 0 is out of range"),
        "{}",
        d.message
    );
    assert!(d.message.contains("lib.mz"), "{}", d.message);
}

#[test]
fn automation_scope_must_name_a_real_section_and_bars() {
    let piece = |automate: &str| {
        format!(
            "{PART}track t = p -> synth.studio() -> [fx(\"fx.gain\", {{ id: \"g\", gain_db: 0dB }})] -> master\n{automate}\n"
        )
    };
    // `form a:2`: bars 1..3 is the whole section, end bar exclusive.
    let ws = compile(&piece(
        "automate t.g.gain_db in a [bars 1..3]: -12dB -> 0dB smooth",
    ))
    .unwrap_or_else(|e| panic!("{}", messages(&e)));
    assert_eq!(ws.topology.automations.len(), 1);
    compile(&piece(
        "automate t.g.gain_db in a#1 [bars 2..3]: -12dB -> 0dB smooth",
    ))
    .unwrap_or_else(|e| panic!("{}", messages(&e)));

    // An unknown section used to fall back to the first section.
    let src = piece("automate t.g.gain_db in b [bars 1..2]: -12dB -> 0dB smooth");
    let errors = compile_errors(&src);
    assert_eq!(errors.len(), 1, "{}", messages(&errors));
    assert_eq!(errors[0].code, "E0343");
    assert!(
        errors[0].message.contains("unknown section `b`"),
        "{}",
        errors[0].message
    );
    assert!(
        errors[0].message.contains("`a`"),
        "candidates: {}",
        errors[0].message
    );
    let full = format!("{HEAD}{src}");
    assert_eq!(
        &full[errors[0].span.start as usize..errors[0].span.end as usize],
        "b"
    );
    let errors = compile_errors(&piece("automate t.g.gain_db in a#2: -12dB -> 0dB smooth"));
    assert_eq!(errors[0].code, "E0343", "{}", messages(&errors));

    // Bar 0 is rejected by the parser (E0138) before evaluation.
    let errors = compile_errors(&piece(
        "automate t.g.gain_db in a [bars 0..2]: -12dB -> 0dB smooth",
    ));
    assert_eq!(errors.len(), 1, "0..2: {}", messages(&errors));
    assert_eq!(errors[0].code, "E0138", "0..2: {}", messages(&errors));

    // Reversed, empty and overlong bar ranges.
    for bars in ["3..1", "2..2", "1..4"] {
        let src = piece(&format!(
            "automate t.g.gain_db in a [bars {bars}]: -12dB -> 0dB smooth"
        ));
        let errors = compile_errors(&src);
        assert_eq!(errors.len(), 1, "{bars}: {}", messages(&errors));
        assert_eq!(errors[0].code, "E0344", "{bars}: {}", messages(&errors));
        assert!(
            errors[0].message.contains("has 2 bars"),
            "{}",
            errors[0].message
        );
    }
}

#[test]
fn device_arguments_of_the_wrong_kind_or_given_twice_are_errors() {
    // A parameter set by position and again by name.
    assert_eq!(
        kind("let probe = synth.studio(-6dB, gain_db = -3dB)"),
        EvalErrorKind::DuplicateArgument {
            callee: "synth.studio".to_owned(),
            name: "gain_db".to_owned(),
        }
    );
    // Values of the wrong kind used to be dropped silently.
    for (src, name) in [
        (
            "let probe = synth.studio(voice_mode = \"Legato\")",
            "voice_mode",
        ),
        ("let probe = fx(\"fx.comp\", { sidechain: 3 })", "sidechain"),
        ("let probe = fx(\"fx.gain\", { id: 3 })", "id"),
        (
            "let probe = fx(\"fx.reverb\", { decay: \"long\" })",
            "decay",
        ),
        ("let probe = fx(\"fx.delay\", { time: \"8th\" })", "time"),
        ("let probe = fx(\"fx.convolution\", { ir: 3 })", "ir"),
    ] {
        match kind(src) {
            EvalErrorKind::ArgumentType { name: found, .. } => assert_eq!(found, name, "{src}"),
            other => panic!("{src}: {other:?}"),
        }
    }
    // An unknown key in a `vocal.synth` options record.
    match kind("let probe = vocal.synth({ voice: \"alto\", vibrato_rat: 5 })") {
        EvalErrorKind::UnknownDeviceParameter {
            device,
            name,
            valid,
        } => {
            assert_eq!(device, "vocal.synth");
            assert_eq!(name, "vibrato_rat");
            assert!(valid.iter().any(|v| v == "vibrato_rate_hz"), "{valid:?}");
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        kind("let probe = vocal.synth(opts = { cfgg: 2 })"),
        EvalErrorKind::UnknownDeviceParameter { .. }
    ));
    // `null` still leaves a parameter at its default.
    assert!(matches!(
        value("let probe = fx(\"fx.reverb\", { decay: null, id: null })"),
        Value::Device(_)
    ));
    assert!(matches!(
        value("let probe = synth.studio(voice_mode = PolyLegato)"),
        Value::Device(_)
    ));
}

#[test]
fn a_position_outside_its_section_is_an_error() {
    let ws = compile(&format!(
        "{PART}let end = at(\"a\", 3, 1)\ncheck end == 8beats\ncheck at(\"a\", 2, 3) == 6beats\n\
         track t = p -> synth.studio() -> master\n"
    ))
    .unwrap_or_else(|e| panic!("{}", messages(&e)));
    assert!(ws.check_assertions.iter().all(|c| c.passed));
    for position in ["9, 1", "0, 1", "1, 0", "3, 2"] {
        let text = messages(&compile_errors(&format!(
            "{PART}let x = at(\"a\", {position})\ntrack t = p -> synth.studio() -> master\n"
        )));
        assert!(
            text.contains("outside section `a#1`, which has 2 bars"),
            "{position}: {text}"
        );
    }
}

#[test]
fn has_and_get_are_lenient_for_every_value_with_fields() {
    // `std/automation.mz` takes a curve or a constant level; telling them apart
    // must not read `.points` of a number.
    assert!(is_true(
        "let c = curve([[0beats, -3.0], [4beats, -6.0]])\nlet probe = has(c, \"points\") && !has(-6dB, \"points\")"
    ));
    assert_eq!(
        number("let c = curve([[0beats, -3.0]])\nlet probe = len(get(c, \"points\", []))"),
        1.0
    );
    assert_eq!(number("let probe = len(get(-6dB, \"points\", []))"), 0.0);
    assert!(is_true(
        "let p = note(c4, 2beats)\nlet probe = get(p, \"span\", 0) == 2beats && !has(p, \"pitch\")"
    ));
    assert!(is_true(
        "let probe = !has([1, 2], \"start\") && get(null, \"a\", 4) == 4"
    ));
}

#[test]
fn min_max_and_clamp_reject_mixed_dimensions() {
    let (error, text) = failure("let probe = min(1s, 2Hz)");
    assert_eq!(text, "min(1s, 2Hz)");
    assert_eq!(error.code().map(|c| c.as_str()), Some("E0342"));
    assert_eq!(
        error.kind,
        EvalErrorKind::DimensionMismatch {
            function: "min",
            lhs: "time in seconds",
            rhs: "frequency",
        }
    );
    assert!(matches!(
        kind("let probe = max(-6dB, 1beats)"),
        EvalErrorKind::DimensionMismatch {
            function: "max",
            ..
        }
    ));
    assert!(matches!(
        kind("let probe = clamp(1beats, 0s, 2s)"),
        EvalErrorKind::DimensionMismatch {
            function: "clamp",
            ..
        }
    ));
    // A quantity never meets a plain number (DESIGN 37).
    for src in [
        "let probe = max(0, -6dB)",
        "let probe = min(2beats, 1)",
        "let probe = clamp(3beats, 0, 2beats)",
        "let probe = clamp(5kHz, 500, 18000)",
    ] {
        assert!(
            matches!(kind(src), EvalErrorKind::DimensionMismatch { .. }),
            "{src}"
        );
    }
    // Same dimensions keep it; pitches and ratios are plain readings.
    assert!(
        matches!(value("let probe = max(-12dB, -6dB)"), Value::Num { value, dim: DimHint::Db, .. } if value == -6.0)
    );
    assert!(matches!(
        value("let probe = clamp(3beats, 0beats, 2beats)"),
        Value::Num {
            dim: DimHint::Ticks,
            ..
        }
    ));
    assert!(matches!(
        value("let probe = max(c4, 61)"),
        Value::Num { value, .. } if value == 61.0
    ));
    assert!(matches!(
        value("let probe = min(50%, 0.7)"),
        Value::Num { value, .. } if value == 0.5
    ));
}

#[test]
fn math_that_overflows_is_an_error_not_infinity() {
    let (error, text) = failure("let probe = [exp(1000)]");
    assert_eq!(text, "exp(1000)");
    assert_eq!(error.code().map(|c| c.as_str()), Some("E0335"));
    assert_eq!(
        error.kind,
        EvalErrorKind::MathOverflow {
            function: "exp",
            value: 1000.0,
        }
    );
    assert!(matches!(
        kind("let probe = exp2(5000)"),
        EvalErrorKind::MathOverflow {
            function: "exp2",
            ..
        }
    ));
    assert!(matches!(
        kind("let probe = pow(10, 400)"),
        EvalErrorKind::MathOverflow {
            function: "pow",
            ..
        }
    ));
    assert!(matches!(
        kind("let probe = db_to_lin(7000)"),
        EvalErrorKind::MathOverflow {
            function: "db_to_lin",
            ..
        }
    ));
    assert!(number("let probe = exp(1)") > 2.71);
    assert_eq!(number("let probe = exp(-1000)"), 0.0);
}
