#![allow(non_snake_case)]
//! `map` in a patch over values that come from outside it: module lists, imported lists and
//! call-site values.

use muz_score::{CompileSession, CompiledWorkspace, compile_source_str, compile_target};
use muz_types::{Diagnostic, PatchOp, PatchProgram};

const HEAD: &str = "piece probe\ntempo 120bpm\nmeter 4/4\nform a:1\n\
                    part q in a {\n  score { | c4:w | }\n}\n";

fn source(patch: &str) -> String {
    format!("{HEAD}{patch}\ntrack t = q -> bank() -> master\n")
}

fn frequencies(p: &PatchProgram) -> Vec<f32> {
    let constant = |r: u16| match p.ops[usize::from(r)] {
        PatchOp::Const(x) => x,
        ref op => panic!("{op:?} is not a constant"),
    };
    p.ops
        .iter()
        .filter_map(|op| match op {
            PatchOp::OscSine { freq, .. } => Some(constant(*freq)),
            _ => None,
        })
        .collect()
}

fn instance(ws: &CompiledWorkspace) -> PatchProgram {
    let mut devices = ws.topology.devices.iter();
    let found = devices.find(|d| d.path.starts_with("t.") && d.patch.is_some());
    found.and_then(|d| d.patch.clone()).expect("t plays bank")
}

fn compile(src: &str) -> Result<PatchProgram, Vec<Diagnostic>> {
    compile_source_str("probe.mz", src).map(|ws| instance(&ws))
}

#[test]
fn W_patch_map_reads_module_lists_of_numbers() {
    let src = source(
        "let RATIOS = [1, 2.5, 4]\nlet COUNT = len(RATIOS)\n\
         patch bank() : Instrument {\n  \
         node a = map(RATIOS, fn(r) => osc.sine(100Hz * r))\n  \
         node b = map(range(COUNT), fn(i) => osc.sine(200Hz * RATIOS[i]))\n  \
         out sum(a) + sum(b)\n}",
    );
    let p = compile(&src).unwrap();
    assert_eq!(frequencies(&p), [100., 250., 400., 200., 500., 800.]);
    // A name for the list, in this module or another, is the list.
    let alias = src.replace(
        "node a = map(RATIOS,",
        "let xs = RATIOS\n  node ys = xs\n  node a = map(ys,",
    );
    let alias = alias.replace("* RATIOS[i]", "* xs[i]");
    let p = compile(&alias).unwrap();
    assert_eq!(frequencies(&p), [100., 250., 400., 200., 500., 800.]);
    // An edit to the list reaches the patch in a session that remembers its lowering.
    let mut session = CompileSession::new();
    for (list, third) in [("[1, 2.5, 4]", 400.), ("[1, 2.5, 3]", 300.)] {
        let ws = session.compile_source_str("probe.mz", &src.replace("[1, 2.5, 4]", list));
        assert_eq!(frequencies(&instance(&ws.unwrap()))[2], third);
    }

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("modes.mz"),
        "let hz = [300Hz, 700Hz]\nlet root = 50Hz\nlet many = range(300)\n",
    )
    .unwrap();
    let main = dir.path().join("main.mz");
    let import = |body: &str| {
        let src = source(&format!(
            "patch bank() : Instrument {{\n  let hz = modes.hz\n  let root = modes.root\n  \
             out sum(map({body}))\n}}"
        ));
        let src = src.replacen(
            "piece probe\n",
            "piece probe\nuse \"./modes.mz\" as modes\n",
            1,
        );
        std::fs::write(&main, src).unwrap();
        compile_target(&main).map(|ws| instance(&ws))
    };
    let p = import("modes.hz, fn(f) => osc.sine(f)").unwrap();
    assert_eq!(frequencies(&p), [300., 700.]);
    let p = import("hz, fn(f) => osc.sine(f) * root / sum(hz)").unwrap();
    assert_eq!(frequencies(&p), [300., 700.]);
    let e = import("modes.many, fn(f) => osc.sine(1Hz * f)").unwrap_err();
    assert!(e.len() == 1 && e[0].message.contains("256"), "{e:#?}");
    let e = import("modes.none, fn(f) => osc.sine(f)").unwrap_err();
    assert!(e.len() == 1 && e[0].code == "E0230", "{e:#?}");
}

#[test]
fn W_patch_map_reads_call_site_values_and_shared_tables() {
    let src = source(
        "fn edge(k) = [[-1, -k], [1, k]]\n\
         patch bank(voices: Scalar = 2, drive: Scalar = 0.5) : Instrument {\n  \
         let points = edge(drive)\n  \
         node xs = map(range(voices), fn(i) => shape(osc.sine(100Hz * (i + 1)), points))\n  \
         out sum(xs)\n}",
    );
    let play = |call: &str| compile(&src.replace("-> bank()", &format!("-> {call}")));
    // The number of elements is a constructor value like any compile-time slot.
    let p = play("bank(voices = 4)").unwrap();
    assert_eq!(frequencies(&p), [100., 200., 300., 400.]);
    assert_eq!(p.shape_tables[3][1], [1., 0.5]);
    let ws = compile_source_str("probe.mz", &src).unwrap();
    assert!(ws.patches["bank"].is_compile_time_param("voices"));

    // A computed table cannot differ between elements, and says so at the name.
    let own = src.replace("points))", "edge(i)))");
    let e = compile(&own).unwrap_err();
    assert!(e.iter().any(|d| d.code == "E0248"), "{e:#?}");
}
