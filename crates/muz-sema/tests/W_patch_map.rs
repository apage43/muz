#![allow(non_snake_case)]
//! Lists in patches: what `range`, `map`, `sum` and `xs[i]` accept, and where their errors
//! point.

use muz_sema::{ModuleAnalysis, QueryDb};
use muz_types::*;

fn check(body: &str) -> (String, ModuleAnalysis) {
    let src = format!("patch p(amount: Ratio = 50%) : Instrument {{\n{body}\n}}\n");
    let a = QueryDb::check_source_once("p.mz", &src);
    (src, a)
}

fn ok(body: &str) -> PatchProgram {
    let (_, a) = check(body);
    assert!(a.diagnostics.is_empty(), "{body}\n{:#?}", a.diagnostics);
    a.patches["p"].program.clone()
}

/// The one diagnostic of `body`: its code, the source it points at, and its message.
#[track_caller]
fn error(body: &str, code: DiagCode, at: &str, message: &str) {
    let (src, a) = check(body);
    let [d] = &a.diagnostics[..] else {
        panic!("{body}\n{:#?}", a.diagnostics);
    };
    let found = &src[d.span.start as usize..d.span.end as usize];
    assert_eq!((d.code, found), (code, at), "{d:?}");
    assert!(d.message.contains(message), "{}", d.message);
}

fn count(p: &PatchProgram, f: impl Fn(&PatchOp) -> bool) -> usize {
    p.ops.iter().filter(|op| f(op)).count()
}

#[test]
fn W_patch_map_gives_each_element_its_own_state() {
    let p = ok("  node xs = map(range(5), fn(i) => osc.sine(note.freq * (i + 1)))\n  out sum(xs)");
    let mut slots: Vec<u16> = p
        .ops
        .iter()
        .filter_map(|op| match op {
            PatchOp::OscSine { state_slot, .. } => Some(*state_slot),
            _ => None,
        })
        .collect();
    slots.dedup();
    assert_eq!(slots.len(), 5);
    assert_eq!(count(&p, |op| matches!(op, PatchOp::Add(..))), 4);
}

#[test]
fn W_patch_lists_come_from_ranges_literals_and_other_lists() {
    // Two parallel lists, a list over a list, nesting, and lists written in place.
    ok(
        "  let ratios = [1.0, 2.76, 5.4]\n  let gains = map(range(3), fn(i) => 1.0 / (i + 1))\n  \
        node modes = map(range(3), fn(i) => resonator(note.gate, note.freq * ratios[i], 1s) * gains[i])\n  \
        node soft = map(modes, fn(x) => tanh(x))\n  out stereo(sum(soft), soft[-1])",
    );
    let p = ok("  out sum(map([200Hz, 300Hz], fn(f) => \
                sum(map(range(1, 7, 2), fn(k) => osc.sine(f * k)))))");
    assert_eq!(count(&p, |op| matches!(op, PatchOp::OscSine { .. })), 6);
    // Constant elements reach compile-time slots; a parameter in one makes it compile-time.
    let (_, a) = check(
        "  let times = [5ms, amount * 10ms]\n  \
         node es = map(times, fn(t) => env.adsr(t, 90ms, 50%, 200ms))\n  out sum(es)",
    );
    assert!(a.diagnostics.is_empty(), "{:#?}", a.diagnostics);
    assert!(a.patches["p"].is_compile_time_param("amount"));
    // A range may be empty, count down or hold one step, as in score code.
    let oscs = |range: &str| {
        let p = ok(&format!(
            "  out sum(map({range}, fn(i) => osc.sine(100Hz * i))) + note.gate"
        ));
        count(&p, |op| matches!(op, PatchOp::OscSine { .. }))
    };
    let ranges = ["range(0)", "range(5, 2)", "range(1)", "range(5, 2, -1)"];
    assert_eq!(ranges.map(oscs), [0, 0, 1, 3]);
    // An element may name the same things as the next `map` does.
    ok(
        "  node a = map(range(2), fn(i) { let f = 100Hz * (i + 1)\n osc.sine(f) })\n  \
        node b = map(range(2), fn(i) { let f = 200Hz * (i + 1)\n osc.saw(f) })\n  \
        out sum(a) + sum(b)",
    );
    // Each element reads its own table literal.
    let p = ok("  node xs = map(range(1, 3), fn(i) => \
                shape(osc.sine(note.freq), [[-1, -0.1 * i], [1, 0.1 * i]]))\n  out sum(xs)");
    assert_eq!(p.shape_tables[0][1], [1., 0.1]);
    assert_eq!(p.shape_tables[1][1], [1., 0.2]);
}

#[test]
fn W_patch_list_errors_point_at_the_mistake() {
    use DiagCode::*;
    let xs = "  node xs = map(range(3), fn(i) => osc.sine(100Hz * (i + 1)))\n";
    error(&format!("{xs}  out xs"), E0230, "xs", "sum(xs)");
    error(&format!("{xs}  out xs[3]"), E0230, "3", "3 elements");
    error(
        &format!("{xs}  out xs[note.gate]"),
        E0236,
        "note.gate",
        "constant",
    );
    error("  out range(3)", E0230, "range(3)", "sum(xs)");
    error(
        "  out sum(note.freq)",
        E0230,
        "note.freq",
        "expected a list",
    );
    error("  out sum(range(1000))", E0230, "range(1000)", "256");
    error("  out sum(range(2.5))", E0230, "2.5", "whole");
    error("  out sum(range(0, 4, 0))", E0230, "range(0, 4, 0)", "step");
    error("  out sum(map(range(2), abs))", E0230, "abs", "fn(x)");
    error("  out sum([1Hz, 2s])", E0201, "sum([1Hz, 2s])", "");
    // An error every element has is reported once, and names a later element.
    error(
        "  node ys = map(range(3), fn(i) => osc.sine(nope))\n  out sum(ys)",
        E0203,
        "nope",
        "undefined identifier `nope` in `patch`",
    );
    error(
        "  node ys = map(range(3), fn(i) => clip(note.gate, 0, 1 / (2 - i)))\n  out sum(ys)",
        E0246,
        "1 / (2 - i)",
        "(in element 2 of `map`)",
    );
    error(
        "  node ys = map(range(3), fn(i) { node d = delay.read(5ms, 9ms)\n d })\n  out sum(ys)",
        E0239,
        "d",
        "never written",
    );
    error(
        "  let ys = map(range(3), fn(i) => osc.sine(100Hz))\n  out sum(ys)",
        E0210,
        "osc.sine(100Hz)",
        "`let`",
    );
    error(
        "  node ys = map(range(3), fn(i) { let k = i })\n  out sum(ys)",
        E0230,
        "{ let k = i }",
        "without a value",
    );
    error(
        "  node ys = map(range(3), fn(i) { out note.gate\n i })\n  out sum(ys)",
        E0230,
        "out note.gate",
        "element's value",
    );
    error(
        "  node ys = map(range(3), fn(amount) => amount)\n  out sum(ys)",
        E0241,
        "amount",
        "already bound",
    );
    error(
        "  out sum(map(range(2), fn(i) => sum(map(range(2), fn(i) => 1.0 * i))))",
        E0241,
        "i",
        "already bound",
    );
    // After the element, the name means the outer binding again.
    for (outer, inner, read) in [
        ("let f = [1, 2]", "let f = [i]\n f[0]", "f[1]"),
        ("let f = 0.5", "let f = [i]\n f[0]", "clip(note.gate, 0, f)"),
        (
            "let f = [[-1, -1], [1, 1]]",
            "let f = [[-1, i], [1, i]]\n shape(note.vel, f)",
            "shape(note.gate, f)",
        ),
        (
            "node f = delay.read(5ms, 9ms)\n  delay.write(f, note.gate)",
            "node f = delay.read(5ms, 9ms)\n delay.write(f, i)\n f",
            "f",
        ),
    ] {
        error(
            &format!(
                "  {outer}\n  node a = map(range(2), fn(i) {{ {inner} }})\n  out sum(a) * {read}"
            ),
            E0241,
            "f",
            "already bound",
        );
    }
    error(
        "  out sum(map(range(2), fn(f: Freq) => note.gate))",
        E0202,
        "f",
        "takes Hz, found Scalar",
    );
    error(
        "  out sum(map(range(1), fn(i) { oversample(2)\n i }))",
        E0230,
        "oversample(2)",
        "outside `map`",
    );
    error(
        "  node ys = map(range(3), fn(i) => shape(note.gate, points(i)))\n  out sum(ys)",
        E0248,
        "i",
        "`map`",
    );
}

#[test]
fn W_patch_map_expansion_is_bounded() {
    let nested =
        "sum(map(range(256), fn(i) => sum(map(range(256), fn(k) => osc.sine(1Hz * i * k)))))";
    let flat = vec!["sum(range(256))"; 300].join(" + ");
    // Elements that add no instructions count too.
    let visits = "0.0\n  let r = range(256)\n  node z = sum(map(r, fn(a) {\n    \
                  let x = map(r, fn(b) {\n      let y = map(r, fn(c) => c)\n      y[0]\n    })\n    \
                  x[0]\n  }))";
    // Later lists, also short ones, do not report the limit again.
    let later: String = (0..33)
        .map(|k| format!("  let a{k} = map(r, fn(j) => j)\n"))
        .collect();
    let later = format!("0.0\n  let r = range(256)\n{later}  node z = sum(range(3)) + note.vel");
    for body in [nested, &flat, visits, &later] {
        let (_, a) = check(&format!("  out {body}"));
        let found: Vec<_> = a.diagnostics.iter().map(|d| d.message.as_str()).collect();
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].contains("more than 8192 instructions"),
            "{found:?}"
        );
    }
}

#[test]
fn W_patch_readers_of_one_zone_list_store_it_once() {
    let zones = |p: &PatchProgram| {
        let path = |z: &SampleZoneSpec| z.path.clone();
        p.sample_zones.iter().map(path).collect::<Vec<_>>()
    };
    let lists = |p: &PatchProgram| {
        let list = |op: &PatchOp| match *op {
            PatchOp::ZoneReader {
                first_zone,
                zone_count,
                ..
            } => Some((first_zone, zone_count)),
            _ => None,
        };
        p.ops.iter().filter_map(list).collect::<Vec<_>>()
    };
    let a = "  let a = [{ path: \"a.wav\", hikey: 59 }, { path: \"b.wav\" }]\n";
    let p = ok(&format!(
        "{a}  out sum(map(range(4), fn(i) => zone_reader(a, speed = 1 + 0.001 * i)))"
    ));
    assert_eq!(zones(&p), ["a.wav", "b.wav"]);
    assert_eq!(lists(&p), [(0, 2); 4]);
    // Lists that differ in one field are both stored, in the order they are read.
    let p = ok(&format!(
        "{a}  let b = [{{ path: \"a.wav\", hikey: 60 }}, {{ path: \"b.wav\" }}]\n  \
         out zone_reader(a) + zone_reader(b) + zone_reader(a)"
    ));
    assert_eq!(zones(&p), ["a.wav", "b.wav", "a.wav", "b.wav"]);
    assert_eq!(lists(&p), [(0, 2), (2, 2), (0, 2)]);
}
