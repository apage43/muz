#![allow(non_snake_case)]
//! A statement call (`oversample(n)`, `delay.write(d, x)`) on the last line of a patch,
//! after its `out`, is a statement and not a second output.

use muz_sema::QueryDb;

fn codes(body: &str) -> Vec<String> {
    let src = format!(
        "piece probe\nmeter 4/4\ntempo 120bpm\nform a:1\n\
         patch p() : Instrument {{\n{body}}}\n\
         part lead in a : Mono {{ score {{ | c4:w | }} }}\n\
         track t = lead -> p() -> master\n"
    );
    QueryDb::check_source_once("probe.mz", &src)
        .diagnostics
        .into_iter()
        .map(|d| d.code.to_string())
        .collect()
}

#[test]
fn X_syntax_oversample_after_out_is_a_statement() {
    let got = codes("  node o = osc.saw(note.freq)\n  out stereo(o)\n  oversample(2)\n");
    assert!(got.is_empty(), "{got:?}");
    // It still takes effect as a statement: a bad factor is reported.
    let got = codes("  node o = osc.saw(note.freq)\n  out stereo(o)\n  oversample(3)\n");
    assert_eq!(got, ["E0243"]);
}

#[test]
fn X_syntax_delay_write_after_out_is_a_statement() {
    let got = codes(
        "  node d = delay.read(10ms, 50ms)\n  node o = osc.saw(note.freq)\n  \
         out stereo(d + o)\n  delay.write(d, o + d * 0.5)\n",
    );
    assert!(got.is_empty(), "{got:?}");
}

#[test]
fn X_syntax_a_value_after_out_is_still_a_second_output() {
    let got = codes("  node o = osc.saw(note.freq)\n  out stereo(o)\n  stereo(o)\n");
    assert_eq!(got, ["E0242"]);
}
