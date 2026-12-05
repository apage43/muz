#![allow(non_snake_case)]
//! Each compiled instruction keeps the span of the expression it came from, so an engine
//! error naming an instruction is reported at its source; and the compile-time limits the
//! engine enforces are diagnosed here first.

use muz_sema::{CompiledPatch, MAX_DELAY_READ_S, QueryDb};
use muz_types::{Diagnostic, PatchOp};

const SRC: &str = "patch p(cut: Freq = 2kHz) : Instrument {\n  \
                   node o = osc.saw(note.freq)\n  \
                   node f = filter.svf_lp(o, cut, q = 0.7)\n  \
                   out stereo(f * 0.5)\n}\n";

fn compile(src: &str) -> (CompiledPatch, Vec<Diagnostic>) {
    let a = QueryDb::check_source_once("probe.mz", src);
    (a.patches["p"].clone(), a.diagnostics)
}

fn text<'a>(src: &'a str, cp: &CompiledPatch, op: usize) -> &'a str {
    let span = cp.op_span(op as u16).expect("a span");
    &src[span.start as usize..span.end as usize]
}

fn position(cp: &CompiledPatch, f: impl Fn(&PatchOp) -> bool) -> usize {
    cp.program.ops.iter().position(f).expect("the op")
}

#[test]
fn W_patch_every_instruction_has_the_span_it_was_lowered_from() {
    let (cp, ds) = compile(SRC);
    assert!(ds.is_empty(), "{ds:#?}");
    assert_eq!(cp.op_spans.len(), cp.program.ops.len());
    assert_eq!(cp.file, "probe.mz");
    for span in &cp.op_spans {
        assert!(span.start >= cp.span.start && span.end <= cp.span.end && span.start < span.end);
    }
    let saw = position(&cp, |op| matches!(op, PatchOp::OscSaw { .. }));
    assert_eq!(text(SRC, &cp, saw), "osc.saw(note.freq)");
    let svf = position(&cp, |op| matches!(op, PatchOp::FilterSvfLp { .. }));
    assert_eq!(text(SRC, &cp, svf), "filter.svf_lp(o, cut, q = 0.7)");
    let param = position(&cp, |op| matches!(op, PatchOp::Param(_)));
    assert_eq!(text(SRC, &cp, param), "cut");
    let freq = position(&cp, |op| matches!(op, PatchOp::NoteFreq));
    assert_eq!(text(SRC, &cp, freq), "note.freq");
}

#[test]
fn W_patch_an_engine_rejection_points_at_the_instruction_source() {
    let (cp, _) = compile(SRC);
    let svf = position(&cp, |op| matches!(op, PatchOp::FilterSvfLp { .. }));
    let d = cp.engine_rejection(Some(svf as u16), "invalid program");
    assert_eq!(d.code, "E0249");
    assert_eq!(d.file, "probe.mz");
    assert_eq!(
        &SRC[d.span.start as usize..d.span.end as usize],
        "filter.svf_lp(o, cut, q = 0.7)"
    );
    assert!(d.message.contains("`p`") && d.message.contains("invalid program"));
    // Without an instruction, or with one out of range, it points at the declaration.
    for op in [None, Some(999)] {
        assert_eq!(cp.engine_rejection(op, "x").span, cp.span);
    }
}

#[test]
fn W_patch_delay_read_max_s_is_capped() {
    let src = |max: &str| {
        format!(
            "patch p() : Fx {{\n  node d = delay.read(10ms, max_s = {max})\n  \
             delay.write(d, audio.in_l, 0.3, 0.0)\n  out stereo(d)\n}}\n"
        )
    };
    let ok = src(&format!("{MAX_DELAY_READ_S}s"));
    let (_, ds) = compile(&ok);
    assert!(ds.is_empty(), "{ds:#?}");
    for max in ["10.5s", "3600s", "20000ms"] {
        let bad = src(max);
        let (_, ds) = compile(&bad);
        assert_eq!(ds.len(), 1, "{max}: {ds:#?}");
        assert_eq!(ds[0].code, "E0246");
        let at = bad.find(max).unwrap() as u32;
        assert_eq!(ds[0].span.start, at, "{max}: points at `max_s`");
        assert!(ds[0].message.contains("at most"), "{}", ds[0].message);
    }
}

#[test]
fn W_patch_an_empty_zone_range_is_an_error() {
    let src = |range: &str| {
        format!(
            "patch p() : Instrument {{\n  \
             node z = zone_reader([{{ path: \"a.wav\" }}, {{ path: \"b.wav\", {range} }}])\n  \
             out stereo(z)\n}}\n"
        )
    };
    let (_, ds) = compile(&src("offset_s: 0.1, end_s: 0.2"));
    assert!(ds.is_empty(), "{ds:#?}");
    for range in [
        "offset_s: 0.2, end_s: 0.2",
        "offset_s: 0.3, end_s: 0.1",
        "end_s: 0",
    ] {
        let bad = src(range);
        let (_, ds) = compile(&bad);
        assert_eq!(ds.len(), 1, "{range}: {ds:#?}");
        assert_eq!(ds[0].code, "E0247");
        let at = bad.find("{ path: \"b.wav\"").unwrap() as u32;
        assert_eq!(ds[0].span.start, at, "{range}: points at the zone");
    }
}

/// The engine reads zone channels 0 (both), 1 (left) and 2 (right); any other channel is a
/// compile error rather than a program the engine refuses.
#[test]
fn W_patch_zone_reader_channel_is_0_1_or_2() {
    let src = |ch: &str| {
        format!(
            "patch p() : Instrument {{\n  \
             node z = zone_reader([{{ path: \"a.wav\" }}], channel = {ch})\n  out stereo(z)\n}}\n"
        )
    };
    for ch in ["0", "1", "2"] {
        let (_, ds) = compile(&src(ch));
        assert!(ds.is_empty(), "{ch}: {ds:#?}");
    }
    for ch in ["3", "255"] {
        let bad = src(ch);
        let (_, ds) = compile(&bad);
        assert_eq!(ds.len(), 1, "{ch}: {ds:#?}");
        assert_eq!(ds[0].code, "E0246");
        let at = bad.find(&format!("= {ch})")).unwrap() as u32 + 2;
        assert_eq!(ds[0].span.start, at, "{ch}: points at the channel");
    }
}
