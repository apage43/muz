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
