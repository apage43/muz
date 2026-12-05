//! Verification of the patch wiring on inputs the first tests did not cover: bare patch
//! values, wrappers, kit pads and Fx chains, call-site values in capped compile-time slots,
//! parameter defaults that read other parameters, and literal tables that read parameters.
#![allow(non_snake_case)]

use muz_score::{CompiledWorkspace, compile_source_str};
use muz_types::{Diagnostic, PatchOp, PatchProgram};

const HEAD: &str = "piece probe\ntempo 120bpm\nmeter 4/4\nform a:1\n\
                    part q in a {\n  score { | c4:w | }\n}\n";

fn compile(body: &str) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
    compile_source_str("probe.mz", &format!("{HEAD}{body}"))
}

fn ok(body: &str) -> CompiledWorkspace {
    compile(body).unwrap_or_else(|e| panic!("{body}\n{e:#?}"))
}

fn errors(body: &str) -> Vec<Diagnostic> {
    match compile(body) {
        Ok(_) => panic!("expected errors for:\n{body}"),
        Err(e) => e,
    }
}

fn at(body: &str, needle: &str) -> u32 {
    let src = format!("{HEAD}{body}");
    src.find(needle)
        .unwrap_or_else(|| panic!("`{needle}` not in source")) as u32
}

fn programs(ws: &CompiledWorkspace, prefix: &str) -> Vec<PatchProgram> {
    ws.topology
        .devices
        .iter()
        .filter(|d| d.path.starts_with(prefix))
        .filter_map(|d| d.patch.clone())
        .collect()
}

fn release_s(p: &PatchProgram) -> f32 {
    p.ops
        .iter()
        .find_map(|op| match op {
            PatchOp::EnvAdsr { release_s, .. } => Some(*release_s),
            _ => None,
        })
        .expect("an env.adsr")
}

const ENV_PATCH: &str = "patch tone(rel: Time = 100ms, cutoff: Freq = 2kHz) : Instrument {\n\
                         node e = env.adsr(1ms, 10ms, 50%, rel)\n\
                         node o = filter.svf_lp(osc.saw(note.freq), cutoff)\n\
                         out stereo(o * e)\n}\n";

#[test]
fn W_patch_verify_bare_patch_value_compile_time_param_is_not_automatable() {
    let body = format!(
        "{ENV_PATCH}track t = q -> tone -> master\n\
         automate t.instrument.rel = curve([[0beats, 100ms], [2beats, 1s]])\n"
    );
    let errs = errors(&body);
    assert!(errs.iter().any(|d| d.code == "E0244"), "{errs:#?}");
}

#[test]
fn W_patch_verify_wrapper_function_and_closure_calls_compile_their_instances() {
    let ws = ok(&format!(
        "{ENV_PATCH}fn mk(r) = tone(rel = r)\n\
         track a = q -> mk(700ms) -> master\n\
         track b = q -> map([1.5s], fn(r) => tone(r))[0] -> master\n"
    ));
    assert!((release_s(&programs(&ws, "a.")[0]) - 0.7).abs() < 1e-6);
    assert!((release_s(&programs(&ws, "b.")[0]) - 1.5).abs() < 1e-6);
    // A wrong unit inside the wrapper points at the argument in the wrapper.
    let body = format!("{ENV_PATCH}fn mk(r) = tone(cutoff = r)\ntrack a = q -> mk(2s) -> master\n");
    let errs = errors(&body);
    assert_eq!(errs[0].code, "E0346", "{errs:#?}");
}

#[test]
fn W_patch_verify_fx_patch_calls_compile_their_instances() {
    let ws = ok("patch slap(t: Time = 50ms) : Fx {\n  \
                 node d = delay.read(t, max_s = t)\n  \
                 delay.write(d, audio.in_l, feedback = 0.0, damping = 0.0)\n  \
                 out stereo(audio.in_l + d, audio.in_r + d)\n}\n\
                 track t = q -> synth.studio() -> slap(t = 200ms) -> master\n");
    let p = &programs(&ws, "t.")
        .into_iter()
        .find(|p| p.ops.iter().any(|o| matches!(o, PatchOp::DelayRead { .. })))
        .expect("the slap instance");
    let max = p
        .ops
        .iter()
        .find_map(|o| match o {
            PatchOp::DelayRead { max_s, .. } => Some(*max_s),
            _ => None,
        })
        .unwrap();
    assert!((max - 0.2).abs() < 1e-6, "{max}");
}

#[test]
fn W_patch_verify_call_site_delay_longer_than_the_cap_is_E0246_at_the_argument() {
    // `t` itself is inside its `Time` range; the buffer it asks for is not.
    let body = "patch slap(t: Time = 50ms) : Fx {\n  \
                node d = delay.read(t, max_s = t * 2)\n  \
                delay.write(d, audio.in_l, feedback = 0.0, damping = 0.0)\n  \
                out stereo(audio.in_l + d, audio.in_r + d)\n}\n\
                track t = q -> synth.studio() -> slap(t = 6s) -> master\n";
    let errs = errors(body);
    assert_eq!(errs.len(), 1, "{errs:#?}");
    assert_eq!(errs[0].code, "E0246", "{errs:#?}");
    assert!(errs[0].message.starts_with("patch `slap`:"), "{errs:#?}");
    // The error sits in the patch body, so it is reported at the call.
    assert_eq!(errs[0].span.start, at(body, "slap(t = 6s)"), "{errs:#?}");
    // A call-site value past the declared type's range is E0347 at the argument.
    let body = body.replace("t = 6s", "t = 30s");
    let errs = errors(&body);
    assert_eq!(errs[0].code, "E0347", "{errs:#?}");
    assert_eq!(errs[0].span.start, at(&body, "30s"), "{errs:#?}");
}

#[test]
fn W_patch_verify_kit_pad_patch_calls_compile_their_instances() {
    let ws = ok(&format!(
        "{ENV_PATCH}track d = q -> kit({{ kick: tone(rel = 1.25s) }}) -> master\n"
    ));
    let kit = ws
        .topology
        .devices
        .iter()
        .find(|d| d.path.starts_with("d."))
        .expect("kit device");
    let dbg = format!("{kit:?}");
    assert!(dbg.contains("release_s: 1.25"), "{dbg}");
}

/// A parameter default that reads an earlier parameter reads its declared default, in
/// the device spec and in compile-time slots; a computed table must agree.
#[test]
fn W_patch_verify_computed_tables_read_defaults_like_compile_time_slots() {
    let ws = ok("fn pts(k) = [[-1.0, 0.0 - k], [1.0, k]]\n\
                 patch p(a: Float = 0.25, b: Float = a * 2) : Instrument {\n  \
                 let t = pts(b)\n  \
                 out stereo(shape(osc.sine(note.freq), t))\n}\n\
                 track t = q -> p(a = 0.4) -> master\n");
    let p = &programs(&ws, "t.")[0];
    let spec = &ws
        .topology
        .devices
        .iter()
        .find(|d| d.path.starts_with("t.") && d.patch.is_some())
        .unwrap()
        .spec;
    let b_default = spec
        .params
        .iter()
        .find(|q| q.id == "b")
        .unwrap()
        .default_value;
    assert_eq!(p.shape_tables[0][1][1], b_default, "{:?}", p.shape_tables);
}

/// A literal patch-local table that reads a parameter sees the call-site value.
#[test]
fn W_patch_verify_literal_tables_read_call_site_values() {
    let ws = ok("patch p(k: Float = 0.5) : Instrument {\n  \
                 let t = [[-1.0, 0.0 - k], [1.0, k]]\n  \
                 out stereo(shape(osc.sine(note.freq), t))\n}\n\
                 track t = q -> p(k = 0.75) -> master\n");
    let p = &programs(&ws, "t.")[0];
    assert_eq!(p.shape_tables, vec![vec![[-1.0, -0.75], [1.0, 0.75]]]);
}

#[test]
fn W_patch_verify_undefined_bare_table_name_is_an_error() {
    let body = "patch p() : Instrument {\n  \
                out stereo(shape(osc.sine(note.freq), nosuch))\n}\n\
                track t = q -> p() -> master\n";
    let errs = errors(body);
    assert!(
        errs.iter().any(|d| d.code == "E0203" || d.code == "E0247"),
        "{errs:#?}"
    );
    let _ = at(body, "nosuch");
}

/// Scalars of an imported module (`alias.name`, `alias.record.field`) read in signal and
/// compile-time positions resolve in the full compile; a misspelt one is an error.
#[test]
fn W_patch_verify_imported_scalars_resolve_in_signal_and_constant_positions() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("cal.mz"),
        "let gain = 0.25\nlet flute = { rel: 1.5s }\n",
    )
    .unwrap();
    let piece = |gain: &str| {
        format!(
            "piece probe\nuse \"cal.mz\" as cal\ntempo 120bpm\nmeter 4/4\nform a:1\n\
             part q in a {{\n  score {{ | c4:w | }}\n}}\n\
             patch p() : Instrument {{\n  node e = env.adsr(1ms, 10ms, 50%, cal.flute.rel)\n  \
             out stereo(osc.sine(note.freq) * e * {gain})\n}}\n\
             track t = q -> p() -> master\n"
        )
    };
    let path = dir.path().join("probe.mz");
    std::fs::write(&path, piece("cal.gain")).unwrap();
    let ws = muz_score::compile_target(&path).unwrap_or_else(|e| panic!("{e:#?}"));
    let p = &programs(&ws, "t.")[0];
    assert!((release_s(p) - 1.5).abs() < 1e-6);
    assert!(
        p.ops
            .iter()
            .any(|o| matches!(o, PatchOp::Const(c) if *c == 0.25)),
        "{:?}",
        p.ops
    );
    for typo in ["cal.gainz", "cal.flute.relz", "nomod.gain"] {
        std::fs::write(&path, piece(typo)).unwrap();
        let errs = muz_score::compile_target(&path).err().expect("errors");
        assert!(
            errs.iter()
                .any(|d| matches!(d.code.as_str(), "E0203" | "E0231")),
            "{typo}: {errs:#?}"
        );
    }
}

/// A computed table may read a patch-local constant `let`; only signals are refused.
#[test]
fn W_patch_verify_computed_tables_read_local_constants() {
    // `k` is also read as a signal, so it is a constant `let`, not a table `let`.
    let patch = |k: &str| {
        format!(
            "fn pts(k) = [[-1.0, 0.0 - k], [1.0, k]]\n\
             patch p(amt: Float = 0.5) : Instrument {{\n  \
             let k = {k}\n  let t = pts(k)\n  \
             out stereo(shape(osc.sine(note.freq), t) * k)\n}}\n"
        )
    };
    for k in ["0.3", "amt * 0.6"] {
        let ws = ok(&format!("{}track t = q -> p() -> master\n", patch(k)));
        let p = &programs(&ws, "t.")[0];
        assert!(
            (p.shape_tables[0][1][1] - 0.3).abs() < 1e-6,
            "{k}: {:?}",
            p.shape_tables
        );
    }
    let ws = ok(&format!(
        "{}track t = q -> p(amt = 0.25) -> master\n",
        patch("amt * 0.6")
    ));
    assert!((programs(&ws, "t.")[0].shape_tables[0][1][1] - 0.15).abs() < 1e-6);
    // The parameter reaches the table through the constant, so it is fixed.
    let errs = errors(&format!(
        "{}track t = q -> p() -> master\n\
         automate t.instrument.amt = curve([[0beats, 0.1], [2beats, 0.9]])\n",
        patch("amt * 0.6")
    ));
    assert!(errs.iter().any(|d| d.code == "E0244"), "{errs:#?}");
}

/// A computed table that reads another one depends on that one's parameters, and on its
/// signals: the signal is reported once, at the table that reads it.
#[test]
fn W_patch_verify_computed_tables_read_through_other_tables() {
    let pre = "fn pts(k) = [[-1.0, 0.0 - k], [1.0, k]]\nfn twice(t) = map(t, fn(p) => [p[0], p[1] * 2])\n";
    let errs = errors(&format!(
        "{pre}patch p(amt: Float = 0.25) : Instrument {{\n  \
         let t = pts(amt)\n  let u = twice(t)\n  \
         out stereo(shape(osc.sine(note.freq), u))\n}}\n\
         track t = q -> p() -> master\n\
         automate t.instrument.amt = curve([[0beats, 0.1], [2beats, 0.9]])\n"
    ));
    assert!(errs.iter().any(|d| d.code == "E0244"), "{errs:#?}");
    let ws = ok(&format!(
        "{pre}patch p(amt: Float = 0.25) : Instrument {{\n  \
         let t = pts(amt)\n  let u = twice(t)\n  \
         out stereo(shape(osc.sine(note.freq), u))\n}}\n\
         track t = q -> p(amt = 0.2) -> master\n"
    ));
    assert_eq!(
        programs(&ws, "t.")[0].shape_tables,
        vec![vec![[-1.0, -0.4], [1.0, 0.4]]]
    );
    let body = format!(
        "{pre}patch p() : Instrument {{\n  node s = osc.sine(1Hz)\n  \
         let t = pts(s)\n  let u = twice(t)\n  \
         out stereo(shape(s, u))\n}}\n\
         track t = q -> p() -> master\n"
    );
    let errs = errors(&body);
    assert_eq!(errs.len(), 1, "{errs:#?}");
    assert_eq!(errs[0].code, "E0248", "{errs:#?}");
    assert_eq!(errs[0].span.start, at(&body, "s)\n  let u"));
    // A runtime value read through a `let` that only the table reads.
    let body = format!(
        "{pre}patch p() : Instrument {{\n  let a = note.freq * 2\n  let t = pts(a)\n  \
         out stereo(shape(osc.sine(note.freq), t))\n}}\n\
         track t = q -> p() -> master\n"
    );
    let errs = errors(&body);
    assert_eq!(errs.len(), 1, "{errs:#?}");
    assert_eq!(errs[0].code, "E0248", "{errs:#?}");
    assert_eq!(errs[0].span.start, at(&body, "note.freq * 2"));
}
