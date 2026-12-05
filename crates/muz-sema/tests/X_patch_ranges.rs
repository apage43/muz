#![allow(non_snake_case)]
//! Range checks on patch operator arguments and patch parameter defaults: a compile-time
//! value the engine would clamp is an error at the argument, never a silent clamp.

use muz_sema::QueryDb;
use muz_types::Diagnostic;

fn diags(src: &str) -> Vec<Diagnostic> {
    QueryDb::check_source_once("probe.mz", src).diagnostics
}

fn patch(body: &str) -> String {
    format!("patch p(level: Ratio = 50%) : Instrument {{\n{body}\n}}\n")
}

/// The single diagnostic of `src`, which must carry `code` and start at `needle`.
fn one_error(src: &str, code: &str, needle: &str) -> Diagnostic {
    let ds = diags(src);
    assert_eq!(ds.len(), 1, "{src}\n{ds:#?}");
    assert_eq!(ds[0].code, code, "{src}\n{ds:#?}");
    let at = src
        .find(needle)
        .unwrap_or_else(|| panic!("`{needle}` not in source")) as u32;
    assert_eq!(ds[0].span.start, at, "{src}\n{ds:#?}");
    ds[0].clone()
}

#[test]
fn X_patch_out_of_range_operator_arguments_are_errors_at_the_argument() {
    let cases = [
        ("out stereo(osc.square(note.freq, duty = 3))", "3)"),
        (
            "out stereo(osc(\"square\", note.freq, duty = -0.5))",
            "-0.5",
        ),
        (
            "node o = osc.saw(note.freq)\n  out stereo(filter.svf_lp(o, 2kHz, q = -2))",
            "-2)",
        ),
        (
            "node o = osc.saw(note.freq)\n  out stereo(filter.notch(o, 2kHz, q = 50))",
            "50)",
        ),
        (
            "node o = osc.saw(note.freq)\n  out stereo(filter.svf_hp(o, -5Hz))",
            "-5Hz",
        ),
        ("out stereo(osc.sine(-1Hz))", "-1Hz"),
        (
            "node e = env.adsr(5ms, 50ms, 150%, 100ms)\n  out stereo(osc.sine(note.freq) * e)",
            "150%",
        ),
        (
            "node e = env.adsr(-5ms, 50ms, 80%, 100ms)\n  out stereo(osc.sine(note.freq) * e)",
            "-5ms",
        ),
        (
            "node o = osc.saw(note.freq)\n  out stereo(slew(o, rise = 90s))",
            "90s",
        ),
        (
            "node o = noise.white()\n  out stereo(waveguide.string(o, note.freq, feedback = 1.5))",
            "1.5)",
        ),
    ];
    for (body, needle) in cases {
        let d = one_error(&patch(body), "E0246", needle);
        assert!(d.message.contains("must be"), "{}", d.message);
    }
}

/// A bare number above 1 for `delay.write` `damping` is an error whose message says the
/// value is a fraction, not a cutoff frequency (an older reading of the argument).
#[test]
fn X_patch_delay_write_damping_above_one_is_an_error_with_a_hint() {
    let src = patch(
        "  node env = env.adsr(5ms, 50ms, 80%, 100ms)\n  node src = noise.white() * env\n  \
         node line = delay.read(0.01s, max_s = 0.05s)\n  \
         delay.write(line, src + line * 0.0, feedback = 0.5, damping = 3000)\n  out stereo(line)",
    );
    let d = one_error(&src, "E0246", "3000)");
    assert!(d.message.contains("between 0 and 1"), "{}", d.message);
    assert!(
        d.message.contains("not a cutoff frequency"),
        "{}",
        d.message
    );

    let src = patch(
        "  node src = noise.white()\n  node w = waveguide.string(src, note.freq, damping = 2)\n  \
         out stereo(w)",
    );
    let d = one_error(&src, "E0246", "2)");
    assert!(
        d.message.contains("not a cutoff frequency"),
        "{}",
        d.message
    );
}

/// In-range values, edges included, and runtime signals compile.
#[test]
fn X_patch_in_range_and_runtime_arguments_are_accepted() {
    for body in [
        "out stereo(osc.square(note.freq, duty = 0))",
        "out stereo(osc.square(note.freq, duty = 100%))",
        "node o = osc.saw(note.freq)\n  out stereo(filter.svf_lp(o, 2kHz, q = 0.1))",
        "node o = osc.saw(note.freq)\n  out stereo(filter.svf_lp(o, 2kHz, q = 30))",
        // A signal is not range-checked: its value is not known here.
        "node o = osc.saw(note.freq)\n  out stereo(filter.svf_lp(o, 2kHz, q = note.velocity * 40))",
        // A parameter is checked where its value is written, not where it is read.
        "out stereo(osc.square(note.freq, duty = level * 4))",
        "node e = env.adsr(0s, 0s, 0%, 0s)\n  out stereo(osc.sine(note.freq) * e)",
        "node src = noise.white()\n  node line = delay.read(0.01s, max_s = 0.05s)\n  \
         delay.write(line, src, feedback = -1, damping = 1)\n  out stereo(line)",
    ] {
        let src = patch(body);
        let ds = diags(&src);
        assert!(ds.is_empty(), "{src}\n{ds:#?}");
    }
}

/// A declared default outside the values its type can mean is E0347 at the default.
#[test]
fn X_patch_parameter_defaults_are_range_checked() {
    let cases = [
        ("mix: Ratio = 250%", "250%"),
        ("cutoff: Freq = -5Hz", "-5Hz"),
        ("rel: Time = -1s", "-1s"),
    ];
    for (param, needle) in cases {
        let src =
            format!("patch p({param}) : Instrument {{\n  out stereo(osc.sine(note.freq))\n}}\n");
        let d = one_error(&src, "E0347", needle);
        assert!(d.message.contains("patch `p`"), "{}", d.message);
    }
    for param in [
        "mix: Ratio = 100%",
        "cutoff: Freq = 0Hz",
        "trim: Db = -90dB",
        "k: Float = -400",
    ] {
        let src =
            format!("patch p({param}) : Instrument {{\n  out stereo(osc.sine(note.freq))\n}}\n");
        let ds = diags(&src);
        assert!(ds.is_empty(), "{src}\n{ds:#?}");
    }
}
