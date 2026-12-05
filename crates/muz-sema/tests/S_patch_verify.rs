#![allow(non_snake_case)]
//! Verification probes for the patch lowerer: variations on the original defects that the
//! first-stage tests did not cover.

use muz_sema::QueryDb;
use muz_types::{Diagnostic, PatchOp, PatchProgram};

fn diags(src: &str) -> Vec<Diagnostic> {
    QueryDb::check_source_once("probe.mz", src).diagnostics
}

fn codes(src: &str) -> Vec<String> {
    diags(src).into_iter().map(|d| d.code.to_string()).collect()
}

fn has(src: &str, code: &str, needle: &str) {
    let ds = diags(src);
    assert!(
        ds.iter()
            .any(|d| d.code == code && d.message.contains(needle) && d.span.end > d.span.start),
        "expected {code} mentioning `{needle}` with a span for:\n{src}\ngot {ds:#?}"
    );
}

fn clean_program(src: &str, name: &str) -> PatchProgram {
    let a = QueryDb::check_source_once("probe.mz", src);
    assert!(a.diagnostics.is_empty(), "{src}\n{:#?}", a.diagnostics);
    a.patches[name].program.clone()
}

fn wrap(body: &str) -> String {
    format!("patch p(amt: Ratio = 50%, cut: Freq = 1kHz) : Instrument {{\n{body}\n}}\n")
}

#[test]
fn S_patch_unsupported_forms_in_node_out_and_const_slots() {
    for body in [
        "  node c = amt != 0.25\n  out stereo(osc.saw(note.freq) * c)",
        "  out stereo(osc.saw(note.freq), amt < 1)",
        "  out stereo(osc.saw(note.freq) * detune(amt > 1))",
        "  out stereo(osc.saw(note.freq) * env.adsr(1ms, [1s][0]))",
        "  node c = -\"loud\"\n  out stereo(osc.saw(note.freq) * c)",
    ] {
        let src = wrap(body);
        assert!(
            codes(&src).contains(&"E0230".to_owned()),
            "{body}: {:#?}",
            diags(&src)
        );
    }
    has(
        &wrap("  out stereo(osc.saw(cut.hz))"),
        "E0231",
        "`cut` has no field `hz`",
    );
    // An unbound root in a compile-time slot may be an imported module the first pass
    // cannot see; the complete compile reports it.
    let src = wrap("  out stereo(osc.saw(note.freq) * env.adsr(1ms, nomod.x))");
    assert!(diags(&src).is_empty(), "{:#?}", diags(&src));
    let decl = QueryDb::check_source_once("probe.mz", &src)
        .ast
        .items
        .into_iter()
        .find_map(|it| match it {
            muz_syntax::Item::Patch(p) => Some(p),
            _ => None,
        })
        .unwrap();
    let mut ds = Vec::new();
    muz_sema::compile_patch_with_extern(
        "probe.mz",
        &decl,
        &Default::default(),
        &Default::default(),
        &muz_sema::PatchExternData {
            complete: true,
            ..Default::default()
        },
        &mut ds,
    );
    assert!(
        ds.iter().any(|d| d.code == "E0203"
            && d.message.contains("`nomod`")
            && d.span.end > d.span.start),
        "{ds:#?}"
    );
}

#[test]
fn S_patch_signal_division_by_a_constant_zero_is_error() {
    has(
        &wrap("  let r = 1s / 0\n  out stereo(osc.saw(note.freq) * (r / 1s))"),
        "E0246",
        "division by zero",
    );
    has(
        &wrap("  out stereo(osc.saw(note.freq) / (2 - 2))"),
        "E0246",
        "division by zero",
    );
    // A parameter whose default is zero is not a constant divisor.
    let src = "patch p(g: Float = 0) : Instrument {\n  out stereo(osc.saw(note.freq) / g)\n}\n";
    assert!(diags(src).is_empty(), "{:#?}", diags(src));
}

#[test]
fn S_patch_argument_binding_variations() {
    has(
        &wrap("  out stereo(osc.saw(note.freq, duty = 0.3))"),
        "E0232",
        "`duty`",
    );
    has(
        &wrap("  out stereo(osc.saw(note.freq) * env.adsr(atack = 1ms))"),
        "E0232",
        "did you mean `attack`",
    );
    has(&wrap("  out stereo(noise.white(1))"), "E0234", "at most 0");
    has(
        &wrap("  out stereo(tanh(osc.saw(note.freq), 2))"),
        "E0234",
        "at most 1",
    );
    has(
        &wrap("  out stereo(osc.saw(note.freq) * env.adsr(1ms, min(1s, c = 2s)))"),
        "E0232",
        "`c`",
    );
    has(
        &wrap("  out stereo(osc.saw(min(1kHz, 2kHz, 3s)))"),
        "E0201",
        "",
    );
    // Positional after a named argument fills the next free slot.
    let prog = clean_program(
        &wrap("  out stereo(osc.saw(note.freq) * env.adsr(release = 1s, 2ms))"),
        "p",
    );
    let adsr = prog
        .ops
        .iter()
        .find_map(|op| match op {
            PatchOp::EnvAdsr {
                attack_s,
                release_s,
                ..
            } => Some((*attack_s, *release_s)),
            _ => None,
        })
        .unwrap();
    assert_eq!(adsr, (0.002, 1.0));
}

#[test]
fn S_patch_delay_and_structure_variations() {
    // A parameter is not a delay handle.
    has(
        &wrap(
            "  node d = delay.read(10ms, 50ms)\n  delay.write(cut, d)\n  delay.write(d, d)\n  out stereo(d)",
        ),
        "E0238",
        "`cut`",
    );
    // `out` followed by `return` is a second output.
    has(
        &wrap("  out stereo(osc.saw(note.freq))\n  return stereo(osc.sine(2Hz))"),
        "E0242",
        "only have one `out`",
    );
    has(
        &wrap("  oversample(2Hz)\n  out stereo(osc.saw(note.freq))"),
        "E0201",
        "factor",
    );
    assert_eq!(
        clean_program(
            &wrap("  oversample(factor = 2)\n  out stereo(osc.saw(note.freq))"),
            "p"
        )
        .oversample,
        2
    );
}

#[test]
fn S_patch_unhintable_module_constants_do_not_raise_domain_errors() {
    // The first pass cannot evaluate `50ms * 2`; that must not surface as a spurious
    // domain error in a compile-time slot.
    for body in [
        "  node d = delay.read(10ms, max_s = base)\n  delay.write(d, osc.saw(note.freq))\n  out stereo(d)",
        "  out stereo(osc.saw(note.freq) * env.adsr(1ms, 1s / (base / 1s)))",
        "  oversample(os)\n  out stereo(osc.saw(note.freq))",
        "  out stereo(clip(osc.saw(note.freq), 0 - base / 1s, base / 1s))",
        "  out stereo(osc(wf, note.freq))",
    ] {
        let src = format!(
            "let base = 50ms * 2\nlet os = 2 * 2\nlet wf = 1 + 1\npatch p() : Instrument {{\n{body}\n}}\n"
        );
        let ds = diags(&src);
        assert!(ds.is_empty(), "{body}: {ds:#?}");
    }
    // Known values are still checked, also next to an unknown one.
    let pre = "let zero = 0s\nlet base = 50ms * 2\n";
    has(
        &format!(
            "{pre}patch p() : Instrument {{\n  node d = delay.read(10ms, max_s = zero)\n  delay.write(d, osc.saw(note.freq))\n  out stereo(d)\n}}\n"
        ),
        "E0246",
        "max_s",
    );
    has(
        &format!(
            "{pre}patch p() : Instrument {{\n  out stereo(osc.saw(note.freq) * env.adsr(1ms, base / 0))\n}}\n"
        ),
        "E0246",
        "division by zero",
    );
    has(
        &format!(
            "{pre}patch p() : Instrument {{\n  out stereo(osc.saw(note.freq) * env.adsr(1ms, clamp(base, 2s, 1s)))\n}}\n"
        ),
        "E0246",
        "lower bound",
    );
}

#[test]
fn S_patch_module_tables_in_table_slots() {
    // A module list declared before the patch is accepted in the first pass.
    let src = "let pts = [[-1, -1], [1, 1]]\npatch p() : Instrument {\n  out stereo(shape(osc.saw(note.freq), pts))\n}\n";
    assert!(diags(src).is_empty(), "{:#?}", diags(src));
    // A module number is not a table.
    let src =
        "let k = 3Hz\npatch p() : Instrument {\n  out stereo(shape(osc.saw(note.freq), k))\n}\n";
    has(src, "E0247", "`k` of type");
    // env.mseg segments are never supplied from outside the patch.
    let src = "let segs = [[10ms, 1.0]]\npatch p() : Instrument {\n  out stereo(osc.saw(note.freq) * env.mseg(segs))\n}\n";
    has(src, "E0247", "module binding `segs`");
}

#[test]
fn S_patch_table_slots_reject_values_that_are_not_tables() {
    for (body, code, needle) in [
        (
            "  node s = shape(osc.saw(note.freq), 5)\n  out stereo(s)",
            "E0247",
            "table",
        ),
        (
            "  node s = shape(osc.saw(note.freq), undefined_tbl)\n  out stereo(s)",
            "E0203",
            "`undefined_tbl`",
        ),
        (
            "  node s = shape(osc.saw(note.freq), cut)\n  out stereo(s)",
            "E0247",
            "`cut`",
        ),
        (
            "  node s = shape(osc.saw(note.freq), [[0, 1], 3])\n  out stereo(s)",
            "E0247",
            "point",
        ),
        (
            "  node s = shape(osc.saw(note.freq), [[0, 1, 2], [1, 1]])\n  out stereo(s)",
            "E0247",
            "point",
        ),
        (
            "  node w = wavetable([0.1, 0.2], note.freq)\n  out stereo(w)",
            "E0247",
            "frame",
        ),
        (
            "  node e = env.mseg(nope)\n  out stereo(osc.saw(note.freq) * e)",
            "E0203",
            "`nope`",
        ),
        (
            "  node e = env.mseg([[10ms]])\n  out stereo(osc.saw(note.freq) * e)",
            "E0247",
            "segment",
        ),
    ] {
        has(&wrap(body), code, needle);
    }
    // Valid inline and patch-local tables still lower.
    let prog = clean_program(
        &wrap(
            "  let pts = [[-1, -1], [0, 0.2], [1, 1]]\n  node s = shape(osc.saw(note.freq), pts)\n  node e = env.mseg([[10ms, 1.0], [100ms, 0.5, \"exp\"]])\n  node w = wavetable([[0, 1, 0, -1], [0, 0.5, 0, -0.5]], note.freq)\n  out stereo(s * e + w)",
        ),
        "p",
    );
    assert_eq!(prog.shape_tables[0].len(), 3);
    assert_eq!(prog.wavetables[0].len(), 2);
}

#[test]
fn S_patch_zone_records_are_validated() {
    for (zone, code, needle) in [
        ("{ path: \"a.wav\", lokee: 10 }", "E0232", "`lokee`"),
        (
            "{ path: \"a.wav\", warp: \"stretchy\" }",
            "E0237",
            "stretchy",
        ),
        ("{ lokey: 10 }", "E0235", "`path`"),
    ] {
        has(
            &wrap(&format!(
                "  node z = zone_reader([{zone}])\n  out stereo(z)"
            )),
            code,
            needle,
        );
    }
    let prog = clean_program(
        &wrap(
            "  node z = zone_reader([{ path: \"a.wav\", lokey: 10, warp: \"beats\" }])\n  out stereo(z)",
        ),
        "p",
    );
    assert_eq!(prog.sample_zones.len(), 1);
    assert_eq!(prog.sample_zones[0].lokey, 10);
}
