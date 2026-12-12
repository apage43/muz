#![allow(non_snake_case)]
//! Patch structure and table resolution as seen by `muz-sema` (wave 2, patch wiring).

use muz_sema::QueryDb;
use muz_types::Diagnostic;

fn diags(src: &str) -> Vec<Diagnostic> {
    QueryDb::check_source_once("probe.mz", src).diagnostics
}

/// A trailing block expression after an `out` statement is a second output (E0242), not
/// silently dropped by the parser.
#[test]
fn W_patch_trailing_expression_after_out_is_a_second_out() {
    let src = "patch p() : Instrument {\n  out stereo(0.1)\n  stereo(0.2)\n}\n";
    let ds = diags(src);
    assert_eq!(ds.len(), 1, "{ds:#?}");
    assert_eq!(ds[0].code, "E0242");
    let at = src.find("stereo(0.2)").unwrap() as u32;
    assert_eq!(ds[0].span.start, at, "points at the trailing expression");
}

/// A trailing expression alone, or an `out` alone, is the one output.
#[test]
fn W_patch_single_output_forms_still_compile() {
    for src in [
        "patch p() : Instrument {\n  node o = osc.sine(note.freq)\n  stereo(o)\n}\n",
        "patch p() : Instrument {\n  node o = osc.sine(note.freq)\n  out stereo(o)\n}\n",
    ] {
        let a = QueryDb::check_source_once("probe.mz", src);
        assert!(a.diagnostics.is_empty(), "{src}: {:#?}", a.diagnostics);
        let prog = &a.patches["p"].program;
        assert_ne!(
            prog.out_left, 0,
            "output is the oscillator, not a placeholder"
        );
    }
}

fn patch_decl(src: &str) -> muz_syntax::PatchDecl {
    let a = QueryDb::check_source_once("probe.mz", src);
    a.ast
        .items
        .iter()
        .find_map(|it| match it {
            muz_syntax::Item::Patch(p) => Some(p.clone()),
            _ => None,
        })
        .expect("a patch")
}

fn complete_compile(
    src: &str,
    extern_data: &muz_sema::PatchExternData,
) -> (muz_sema::CompiledPatch, Vec<Diagnostic>) {
    let decl = patch_decl(src);
    let mut ds = Vec::new();
    let cp = muz_sema::compile_patch_instance(
        "probe.mz",
        &decl,
        &Default::default(),
        &Default::default(),
        extern_data,
        &Default::default(),
        &mut ds,
    );
    (cp, ds)
}

fn complete() -> muz_sema::PatchExternData {
    muz_sema::PatchExternData {
        complete: true,
        ..Default::default()
    }
}

const COMPUTED: &str = "patch p(amt: Float = 0.5, k: Float = 1) : Instrument {\n  \
                        node s = osc.sine(note.freq)\n  let t = pts(amt)\n  let u = t\n  \
                        node a = shape(s, u)\n  node b = shape(a, other(k), adaa = true)\n  \
                        out stereo(b)\n}\n";

/// The computed tables a caller must evaluate: table `let`s whose value is a call, then
/// calls written directly as table arguments, with the parameters and signals they read.
#[test]
fn W_patch_computed_tables_are_listed_with_what_they_read() {
    let decl = patch_decl(COMPUTED);
    let cts = muz_sema::computed_tables(&decl);
    let listed: Vec<(Option<&str>, Vec<&str>)> = cts
        .iter()
        .map(|c| (c.let_name, c.params.iter().map(String::as_str).collect()))
        .collect();
    assert_eq!(
        listed,
        vec![(Some("t"), vec!["amt"]), (None, vec!["k"])],
        "{cts:#?}"
    );
    assert!(cts.iter().all(|c| c.signals.is_empty()));
    let lets: Vec<&str> = muz_sema::table_lets(&decl)
        .iter()
        .map(|l| l.name.name.as_str())
        .collect();
    assert_eq!(lets, vec!["t", "u"]);
    let roots = muz_sema::referenced_roots(&decl);
    assert!(roots.contains("pts") && roots.contains("other") && roots.contains("note"));
    assert!(!roots.contains("amt") && !roots.contains("s") && !roots.contains("t"));
}

/// A complete compile reads supplied computed tables, marks the parameters they read as
/// compile-time, and treats a missing one as an error; the first pass accepts it.
#[test]
fn W_patch_complete_compiles_read_or_reject_computed_tables() {
    let decl = patch_decl(COMPUTED);
    let cts = muz_sema::computed_tables(&decl);
    let mut ext = complete();
    for (ct, pts) in cts.iter().zip([
        vec![[-1.0f32, -0.5], [1.0, 0.5]],
        vec![[0.0f32, 0.0], [1.0, 2.0]],
    ]) {
        ext.computed_tables.insert(
            (ct.expr.span.start, ct.expr.span.end),
            muz_sema::PatchTableValue {
                shape: Some(pts),
                ..Default::default()
            },
        );
    }
    let (cp, ds) = complete_compile(COMPUTED, &ext);
    assert!(ds.is_empty(), "{ds:#?}");
    assert_eq!(
        cp.program.shape_tables,
        vec![vec![[-1.0, -0.5], [1.0, 0.5]], vec![[0.0, 0.0], [1.0, 2.0]]]
    );
    assert!(cp.is_compile_time_param("amt") && cp.is_compile_time_param("k"));
    assert!(cp.device_spec.params.iter().all(|p| !p.automatable));

    // Not supplied in a complete compile: an error naming the table, never a default.
    let (_, ds) = complete_compile(COMPUTED, &complete());
    assert_eq!(ds.len(), 2, "{ds:#?}");
    assert!(
        ds.iter()
            .all(|d| d.code == "E0247" && d.message.contains("could not be evaluated")),
        "{ds:#?}"
    );
    // A supplied value that is not a shape table.
    ext.computed_tables
        .values_mut()
        .for_each(|v| v.shape = None);
    let (_, ds) = complete_compile(COMPUTED, &ext);
    assert_eq!(ds.len(), 2, "{ds:#?}");
    assert!(
        ds.iter()
            .all(|d| d.code == "E0247" && d.message.contains("computed table is not")),
        "{ds:#?}"
    );
    // The first pass cannot evaluate them and does not complain.
    assert!(diags(COMPUTED).is_empty(), "{:#?}", diags(COMPUTED));
}

/// In a complete compile, a module table reference that names nothing is an error.
#[test]
fn W_patch_complete_compiles_reject_unresolved_module_tables() {
    let src = "patch p() : Instrument {\n  \
               out stereo(shape(osc.sine(note.freq), cal.flute.cents))\n}\n";
    assert!(diags(src).is_empty());
    let (_, ds) = complete_compile(src, &complete());
    assert_eq!(ds.len(), 1, "{ds:#?}");
    assert_eq!(ds[0].code, "E0203");
    assert!(ds[0].message.contains("cal.flute.cents"));
    // Supplied: read.
    let mut ext = complete();
    ext.shape_tables
        .insert("cal.flute.cents".into(), vec![[4.0, 1.0], [12.0, 2.0]]);
    let (cp, ds) = complete_compile(src, &ext);
    assert!(ds.is_empty(), "{ds:#?}");
    assert_eq!(cp.program.shape_tables, vec![vec![[4.0, 1.0], [12.0, 2.0]]]);
}

/// A computed table cannot read a patch signal (E0248), in every pass.
#[test]
fn W_patch_computed_table_reading_a_signal_is_E0248() {
    let src = "patch p() : Instrument {\n  node s = osc.sine(1Hz)\n  let t = pts(s * 2)\n  \
               out stereo(shape(s, t))\n}\n";
    let ds = diags(src);
    assert_eq!(ds.len(), 1, "{ds:#?}");
    assert_eq!(ds[0].code, "E0248");
    assert_eq!(ds[0].span.start, src.find("s * 2").unwrap() as u32);
    let decl = patch_decl(src);
    let cts = muz_sema::computed_tables(&decl);
    assert_eq!(cts[0].signals.len(), 1);
}

#[test]
fn signal_helpers_reject_state_recursion_dynamic_code_and_captures_at_both_sites() {
    for (body, needle) in [
        ("osc.saw(x)", "stateful"),
        ("helper(x)", "recursive"),
        ("if x > 0 { x } else { 0 }", "fixed arithmetic"),
        ("x * gain", "explicitly"),
        ("x(x)", "named local"),
    ] {
        let src = format!(
            "fn helper(x) = {body}\npatch voice(gain: Float = 0.5) : Instrument {{\n  node a = helper(note.freq)\n  out stereo(a)\n}}\n"
        );
        let errors = diags(&src);
        assert!(
            errors
                .iter()
                .any(|d| d.message.contains(needle)
                    && d.span.start < src.find("patch").unwrap() as u32),
            "{body}: {errors:?}"
        );
        assert!(
            errors
                .iter()
                .any(|d| d.span.start == src.find("helper(note").unwrap() as u32),
            "{body}: {errors:?}"
        );
    }
}

#[test]
fn repeated_signal_expansion_is_bounded_even_without_recursion() {
    let mut src = String::from("fn scale0(x) = x + 1\n");
    for n in 1..14 {
        let prev = n - 1;
        src.push_str(&format!(
            "fn scale{n}(x) = scale{prev}(x) + scale{prev}(x)\n"
        ));
    }
    src.push_str("patch voice() : Instrument { out stereo(scale13(note.velocity)) }\n");
    let errors = diags(&src);
    assert!(
        errors.iter().any(|d| d.message.contains("4096")),
        "{errors:?}"
    );
    assert!(errors.len() < 32);
}

#[test]
fn signal_helper_type_errors_name_the_parameter_and_call() {
    let errors = diags(
        "fn twice(x: Freq) = x * 2\npatch voice() : Instrument { out stereo(twice(10ms)) }\n",
    );
    assert!(
        errors.iter().any(|d| d.message.contains("expects")),
        "{errors:?}"
    );
    assert!(errors.iter().any(|d| d.message.contains("declared here")));
}

#[test]
fn mistyped_patch_operator_suggests_the_live_signature() {
    let errors = diags("patch probe() : Instrument { out stereo(osc.snie(note.freq)) }\n");
    assert!(
        errors.iter().any(|d| d.code == "E0213"
            && d.message.contains("osc.sine(freq")
            && d.message.contains("mz docs fields")),
        "{errors:?}"
    );
}
