//! Patch call-site arguments: values outside the range a parameter's type can mean, and
//! a named argument written twice, are errors located at the argument itself.
#![allow(non_snake_case)]

use muz_score::compile_source_str;
use muz_types::Diagnostic;

const HEAD: &str = "piece probe\ntempo 120bpm\nmeter 4/4\nform a:1\n\
                    part q in a {\n  score { | c4:w | }\n}\n";

const PATCHES: &str = "patch p(cutoff: Freq = 500Hz, mix: Ratio = 50%, rel: Time = 0.2s) : Instrument {\n  \
                       node o = osc.saw(note.freq)\n  \
                       node e = env.adsr(5ms, 50ms, 80%, rel)\n  \
                       out stereo(filter.svf_lp(o, cutoff, q = 0.8) * mix * e)\n}\n\
                       patch fxp(mix: Ratio = 50%) : Fx {\n  \
                       out stereo(audio.in_l * mix, audio.in_r * mix)\n}\n";

fn source(track: &str) -> String {
    format!("{HEAD}{PATCHES}{track}\n")
}

fn errors(track: &str) -> Vec<Diagnostic> {
    match compile_source_str("probe.mz", &source(track)) {
        Ok(_) => panic!("expected errors for:\n{track}"),
        Err(e) => e,
    }
}

fn at(track: &str, needle: &str) -> u32 {
    source(track)
        .rfind(needle)
        .unwrap_or_else(|| panic!("`{needle}` not in source")) as u32
}

#[test]
fn X_patch_call_site_values_outside_the_parameter_range_are_errors_at_the_value() {
    let cases = [
        ("track t = q -> p(mix = 250%) -> master", "250%"),
        ("track t = q -> p(cutoff = -5Hz) -> master", "-5Hz"),
        ("track t = q -> p(rel = -1s) -> master", "-1s"),
        ("track t = q -> p() -> fxp(2) -> master", "2)"),
        ("track t = q -> p(500Hz, -0.1) -> master", "-0.1"),
    ];
    for (track, needle) in cases {
        let errs = errors(track);
        assert_eq!(errs.len(), 1, "{track}: {errs:#?}");
        assert_eq!(errs[0].code, "E0347", "{track}: {errs:#?}");
        assert_eq!(errs[0].span.start, at(track, needle), "{track}: {errs:#?}");
    }
}

#[test]
fn X_patch_call_site_values_inside_the_parameter_range_compile() {
    for track in [
        "track t = q -> p(mix = 100%, cutoff = 25kHz, rel = 0s) -> fxp(0) -> master",
        "track t = q -> p(cutoff = 5Hz) -> fxp(1) -> master",
    ] {
        if let Err(e) = compile_source_str("probe.mz", &source(track)) {
            panic!("{track}: {e:#?}");
        }
    }
}

/// `p(cutoff = 2kHz, cutoff = 3kHz)` is reported at the second `cutoff = 3kHz`.
#[test]
fn X_patch_duplicate_named_argument_is_reported_at_the_argument() {
    let track = "track t = q -> p(cutoff = 2kHz, cutoff = 3kHz) -> master";
    let errs = errors(track);
    assert_eq!(errs.len(), 1, "{errs:#?}");
    assert_eq!(errs[0].code, "E0324", "{errs:#?}");
    assert_eq!(errs[0].span.start, at(track, "cutoff = 3kHz"), "{errs:#?}");
}

/// A declared default outside its type's range is one error, at the default.
#[test]
fn X_patch_default_outside_the_parameter_range_is_one_error_at_the_default() {
    let src = format!(
        "{HEAD}patch w(mix: Ratio = 250%) : Instrument {{\n  out stereo(osc.sine(note.freq) * mix)\n}}\n\
         track t = q -> w() -> master\n"
    );
    let errs = compile_source_str("probe.mz", &src).expect_err("a bad default");
    assert_eq!(errs.len(), 1, "{errs:#?}");
    assert_eq!(errs[0].code, "E0347", "{errs:#?}");
    assert_eq!(errs[0].span.start, src.find("250%").unwrap() as u32);
}
