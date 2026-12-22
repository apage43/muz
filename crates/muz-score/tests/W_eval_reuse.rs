//! Values the evaluator keeps between calls (note records, patch tables) never leak
//! into a call that would compute something else.
#![allow(non_snake_case)]

use muz_score::{CompiledWorkspace, compile_source_str};

fn compile(src: &str) -> CompiledWorkspace {
    compile_source_str("piece.mz", src).unwrap_or_else(|e| panic!("{e:#?}\n{src}"))
}

fn failed_checks(ws: &CompiledWorkspace) -> usize {
    ws.check_assertions.iter().filter(|r| !r.passed).count()
}

/// More patterns than are remembered, each asked for its notes twice, and once more
/// after an edit of a pattern whose records were kept.
#[test]
fn note_records_belong_to_the_pattern_they_were_read_from() {
    let mut src = String::from("piece p\nform a:1\n");
    for i in 0..12 {
        src.push_str(&format!("let p{i} = note({}, 1beats)\n", 48 + i));
    }
    for round in 0..2 {
        for i in 0..12 {
            src.push_str(&format!("check notes(p{i})[0].pitch == {}\n", 48 + i));
            src.push_str(&format!(
                "check notes(p{i}.transpose({}))[0].pitch == {}\n",
                round + 1,
                49 + i + round
            ));
        }
    }
    src.push_str("part v : Poly = p0\ntrack t = v -> synth.studio() -> master\n");
    let ws = compile(&src);
    assert_eq!(ws.check_assertions.len(), 48);
    assert_eq!(failed_checks(&ws), 0, "{:#?}", ws.check_assertions);
}

/// Instances that differ only in a parameter the table does not read share it; those
/// that differ in one it reads, directly or through a constant, do not.
#[test]
fn a_computed_table_follows_the_parameters_it_reads() {
    let ws = compile(
        "piece p\nform a:1\n\
         fn ramp(top) = [[-1.0, 0 - top], [1.0, top]]\n\
         patch q(amount: Float = 0.5, level: Float = 1.0) : Instrument {\n  \
         let k = amount * 0.5\n  \
         let t = ramp(k)\n  \
         out stereo(shape(osc.sine(note.freq), t) * level)\n}\n\
         part v : Poly { score { | c4:w | } }\n\
         track a = v -> q(amount = 0.5) -> master\n\
         track b = v -> q(amount = 0.5, level = 0.25) -> master\n\
         track c = v -> q(amount = 0.8) -> master\n",
    );
    let program = |track: &str| {
        let path = format!("{track}.instrument");
        let device = ws.topology.devices.iter().find(|d| d.path == path);
        let patch = device.and_then(|d| d.patch.as_ref());
        format!("{:?}", patch.expect("a patch instrument").shape_tables)
    };
    assert_eq!(program("a"), program("b"));
    assert_ne!(program("a"), program("c"));
}
