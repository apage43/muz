//! Patches wired end to end in the compiler: each call compiles its own instance, with
//! its constructor values in compile-time operator slots and computed tables; automation
//! of a compile-time parameter is an error; call-site arguments are checked at their own
//! spans; computed and record tables are evaluated; second-pass patch diagnostics are
//! reported instead of falling back to the first pass.
#![allow(non_snake_case)]

use muz_score::{CompiledWorkspace, compile_source_str, compile_target};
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

/// Byte offset of `needle` in the whole compiled source.
fn at(body: &str, needle: &str) -> u32 {
    let src = format!("{HEAD}{body}");
    src.find(needle)
        .unwrap_or_else(|| panic!("`{needle}` not in source")) as u32
}

fn program(ws: &CompiledWorkspace, path: &str) -> PatchProgram {
    ws.topology
        .devices
        .iter()
        .find(|d| d.path == path)
        .and_then(|d| d.patch.clone())
        .unwrap_or_else(|| {
            let paths: Vec<&str> = ws
                .topology
                .devices
                .iter()
                .map(|d| d.path.as_str())
                .collect();
            panic!("no patch device `{path}` in {paths:?}")
        })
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
fn W_patch_each_call_compiles_its_own_compile_time_values() {
    let ws = ok(&format!(
        "{ENV_PATCH}track long = q -> tone(rel = 2s) -> master\n\
         track short = q -> tone() -> master\n\
         track pos = q -> tone(300ms) -> master\n"
    ));
    let inst = |t: &str| {
        ws.topology
            .devices
            .iter()
            .find(|d| d.path.starts_with(&format!("{t}.")) && d.patch.is_some())
            .and_then(|d| d.patch.clone())
            .unwrap()
    };
    assert_eq!(release_s(&inst("long")), 2.0);
    assert!((release_s(&inst("short")) - 0.1).abs() < 1e-6);
    assert!((release_s(&inst("pos")) - 0.3).abs() < 1e-6);
}

/// A patch reading a module `let` that is evaluated after it (because that `let` reads a
/// later one) compiles once the value exists, as the bare patch value and per call.
#[test]
fn W_patch_reading_a_late_evaluated_let_compiles() {
    let ws = ok("let rel = base * 2\n\
                 patch p() : Instrument {\n  node e = env.adsr(1ms, 10ms, 50%, rel)\n  \
                 out stereo(osc.sine(note.freq) * e)\n}\n\
                 let base = 150ms\n\
                 track t = q -> p() -> master\ntrack u = q -> p -> master\n");
    assert!((release_s(&program(&ws, "t.instrument")) - 0.3).abs() < 1e-6);
    assert!((release_s(&program(&ws, "u.instrument")) - 0.3).abs() < 1e-6);
    assert!((release_s(&ws.patches["p"].program) - 0.3).abs() < 1e-6);
}

#[test]
fn W_patch_automating_a_compile_time_parameter_is_E0244() {
    let body = format!(
        "{ENV_PATCH}track t = q -> tone(rel = 2s) -> master\n\
         automate t.instrument.rel = curve([[0beats, 100ms], [2beats, 1s]])\n"
    );
    let errs = errors(&body);
    let e = errs
        .iter()
        .find(|d| d.code == "E0244")
        .unwrap_or_else(|| panic!("{errs:#?}"));
    assert!(
        e.message.contains("`rel`") && e.message.contains("`tone`"),
        "{}",
        e.message
    );
    assert_eq!(e.span.start, at(&body, "t.instrument.rel"));
    assert_eq!(
        e.span.end,
        at(&body, "t.instrument.rel") + "t.instrument.rel".len() as u32
    );
    // A parameter read only as a signal stays automatable.
    ok(&format!(
        "{ENV_PATCH}track t = q -> tone(rel = 2s) -> master\n\
         automate t.instrument.cutoff = curve([[0beats, 1kHz], [2beats, 3kHz]])\n"
    ));
}

#[test]
fn W_patch_constructor_arguments_are_checked_at_their_spans() {
    let cases = [
        ("tone(cutof = 1kHz)", "cutof = 1kHz", "E0323"),
        ("tone(cutoff = 2s)", "2s", "E0346"),
        ("tone(100ms, 1kHz, 3)", "3)", "E0325"),
        ("tone(100ms, rel = 2s)", "rel = 2s", "E0324"),
        ("tone(voice_mode = 3)", "3)", "E0327"),
    ];
    for (call, needle, code) in cases {
        let body = format!("{ENV_PATCH}track t = q -> {call} -> master\n");
        let errs = errors(&body);
        assert_eq!(errs.len(), 1, "{call}: {errs:#?}");
        assert_eq!(errs[0].code, code, "{call}: {errs:#?}");
        assert_eq!(errs[0].span.start, at(&body, needle), "{call}: {errs:#?}");
    }
}

const PTS: &str = "fn pts(k) = [[-1.0, 0.0 - k], [1.0, k]]\n";

fn shape_tables(p: &PatchProgram) -> Vec<Vec<[f32; 2]>> {
    p.shape_tables.clone()
}

#[test]
fn W_patch_computed_table_lets_are_evaluated_per_instance() {
    let ws = ok(&format!(
        "{PTS}patch bend(amt: Float = 0.5) : Instrument {{\n\
         let t = pts(amt)\n\
         let fixed = pts(0.25)\n\
         node o = shape(osc.sine(note.freq), t)\n\
         node f = shape(o, fixed)\n\
         out stereo(f)\n}}\n\
         track a = q -> bend() -> master\n\
         track b = q -> bend(amt = 0.75) -> master\n"
    ));
    let a = shape_tables(&program(&ws, "a.instrument"));
    let b = shape_tables(&program(&ws, "b.instrument"));
    assert_eq!(
        a,
        vec![
            vec![[-1.0, -0.5], [1.0, 0.5]],
            vec![[-1.0, -0.25], [1.0, 0.25]]
        ]
    );
    assert_eq!(
        b,
        vec![
            vec![[-1.0, -0.75], [1.0, 0.75]],
            vec![[-1.0, -0.25], [1.0, 0.25]]
        ]
    );
    // The parameter a computed table reads is fixed at compile time.
    let errs = errors(&format!(
        "{PTS}patch bend(amt: Float = 0.5) : Instrument {{\n\
         let t = pts(amt)\n\
         out stereo(shape(osc.sine(note.freq), t))\n}}\n\
         track a = q -> bend() -> master\n\
         automate a.instrument.amt = curve([[0beats, 0.1], [2beats, 0.9]])\n"
    ));
    assert!(errs.iter().any(|d| d.code == "E0244"), "{errs:#?}");
}

#[test]
fn W_patch_inline_computed_tables_and_wavetables_are_evaluated() {
    let ws = ok(&format!(
        "{PTS}fn frames(n) = map(range(n), fn(i) => [0.0, i, 0.0, 0.0 - i])\n\
         patch w() : Instrument {{\n\
         let fr = frames(3)\n\
         node o = wavetable(fr, freq = note.freq, position = 0.5)\n\
         out stereo(shape(o, pts(0.3)))\n}}\n\
         track t = q -> w() -> master\n"
    ));
    let p = program(&ws, "t.instrument");
    assert_eq!(
        p.wavetables,
        vec![vec![
            vec![0.0, 0.0, 0.0, 0.0],
            vec![0.0, 1.0, 0.0, -1.0],
            vec![0.0, 2.0, 0.0, -2.0]
        ]]
    );
    assert_eq!(p.shape_tables, vec![vec![[-1.0, -0.3], [1.0, 0.3]]]);
}

#[test]
fn W_patch_computed_table_errors_are_reported() {
    // A computed table that is not a valid table of its kind.
    let errs = errors(
        "fn three() = 3\npatch p() : Instrument {\n  let t = three()\n  \
         out stereo(shape(osc.sine(note.freq), t))\n}\ntrack t = q -> p() -> master\n",
    );
    assert!(
        errs.iter()
            .any(|d| d.code == "E0247" && d.message.contains("computed table")),
        "{errs:#?}"
    );
    // A computed table that fails to evaluate.
    let errs = errors(
        "patch p() : Instrument {\n  let t = no_such_fn(1)\n  \
         out stereo(shape(osc.sine(note.freq), t))\n}\ntrack t = q -> p() -> master\n",
    );
    assert!(errs.iter().any(|d| d.code == "E0321"), "{errs:#?}");
    // A computed table cannot read a signal.
    let body = format!(
        "{PTS}patch p() : Instrument {{\n  node s = osc.sine(1Hz)\n  let t = pts(s)\n  \
         out stereo(shape(s, t))\n}}\ntrack t = q -> p() -> master\n"
    );
    let errs = errors(&body);
    let e = errs
        .iter()
        .find(|d| d.code == "E0248")
        .unwrap_or_else(|| panic!("{errs:#?}"));
    assert_eq!(e.span.start, at(&body, "s)\n  out"));
}

#[test]
fn W_patch_module_tables_that_are_not_tables_are_errors() {
    // The first pass cannot see module values; the full compile must not fall back to
    // its result (a default identity table) when it finds the list is not points.
    let body = "let bad = [1, 2, 3]\npatch p() : Instrument {\n  \
                out stereo(shape(osc.sine(note.freq), bad))\n}\ntrack t = q -> p() -> master\n";
    let errs = errors(body);
    assert_eq!(errs.len(), 1, "{errs:#?}");
    assert_eq!(errs[0].code, "E0247");
    assert!(
        errs[0].message.contains("module table `bad`"),
        "{}",
        errs[0].message
    );
    assert_eq!(errs[0].span.start, at(body, "bad))"));
    // A module list used as a signal.
    let errs = errors(
        "let tbl = [[0, 0], [1, 1]]\npatch p() : Instrument {\n  \
         out stereo(osc.sine(note.freq) * tbl)\n}\ntrack t = q -> p() -> master\n",
    );
    assert!(errs.iter().any(|d| d.code == "E0230"), "{errs:#?}");
}

#[test]
fn W_patch_instance_body_errors_point_at_the_call() {
    let body = "patch p(os: Float = 2) : Instrument {\n  oversample(os)\n  \
                out stereo(osc.sine(note.freq))\n}\ntrack t = q -> p(os = 3) -> master\n";
    let errs = errors(body);
    assert_eq!(errs.len(), 1, "{errs:#?}");
    assert_eq!(errs[0].code, "E0243");
    assert!(
        errs[0].message.starts_with("patch `p`:"),
        "{}",
        errs[0].message
    );
    assert_eq!(errs[0].span.start, at(body, "p(os = 3)"));
    // The default instance is fine.
    ok(
        "patch p(os: Float = 2) : Instrument {\n  oversample(os)\n  \
        out stereo(osc.sine(note.freq))\n}\ntrack t = q -> p() -> master\n",
    );
}

#[test]
fn W_patch_record_tables_in_imported_modules_resolve() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("cal.mz"),
        "let flute = { cents: [[4.0, 1.5], [12.0, -2.5]] }\n",
    )
    .unwrap();
    let piece = |table: &str| {
        format!(
            "piece probe\nuse \"cal.mz\" as cal\ntempo 120bpm\nmeter 4/4\nform a:1\n\
             part q in a {{\n  score {{ | c4:w | }}\n}}\n\
             patch p() : Instrument {{\n  node lf = log2(max(note.freq, 100Hz))\n  \
             node c = shape(lf, {table}, adaa = false)\n  \
             out stereo(osc.sine(note.freq) * c)\n}}\n\
             track t = q -> p() -> master\n"
        )
    };
    let path = dir.path().join("probe.mz");
    std::fs::write(&path, piece("cal.flute.cents")).unwrap();
    let ws = compile_target(&path).unwrap_or_else(|e| panic!("{e:#?}"));
    assert_eq!(
        program(&ws, "t.instrument").shape_tables,
        vec![vec![[4.0, 1.5], [12.0, -2.5]]]
    );
    // A misspelt field is an error, not the default table.
    std::fs::write(&path, piece("cal.flute.centz")).unwrap();
    let errs = compile_target(&path).expect_err("errors");
    assert!(
        errs.iter()
            .any(|d| d.code == "E0203" && d.message.contains("cal.flute.centz")),
        "{errs:#?}"
    );
}

#[test]
fn W_patch_shipped_computed_tables_are_real_tables() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("probe.mz");
    std::fs::write(
        &path,
        "piece probe\nuse \"std/physical.mz\" as ph\nuse \"std/synthesis.mz\" as syn\n\
         tempo 120bpm\nmeter 4/4\nform a:1\npart q in a {\n  score { | c4:w | }\n}\n\
         track fl = q -> ph.flue_pipe() -> master\n\
         track wb = q -> syn.wavetable_bass() -> master\n",
    )
    .unwrap();
    let ws = compile_target(&path).unwrap_or_else(|e| panic!("{e:#?}"));
    // The air-jet curve is computed from the supplied offset, not an identity table.
    let fl = program(&ws, "fl.instrument");
    let jet = &fl.shape_tables[0];
    assert_eq!(jet.len(), 64);
    assert!(jet[0][1] > jet[0][0] && jet[63][1] < jet[63][0]);
    let wb = program(&ws, "wb.instrument");
    assert_eq!(wb.wavetables.len(), 1);
    assert_eq!(
        (wb.wavetables[0].len(), wb.wavetables[0][0].len()),
        (16, 128)
    );
}

#[test]
fn woodwind_constructors_select_native_profiles_and_convert_controls() {
    use muz_types::devices::param::synth_woodwind as wind;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("probe.mz");
    std::fs::write(
        &path,
        r#"piece probe
use "std/woodwinds.mz" as ww
tempo 120bpm
meter 4/4
form a:1
part q in a : Mono { score { | c4:w | } }
track fl = q -> ww.concert_flute(breath_level = 12%, vib_rate = 4.8Hz) -> master
track ob = q -> ww.expressive_oboe(formant = 1.7kHz) -> master
track cl = q -> ww.warm_clarinet(cutoff = 3.2kHz) -> master
track bc = q -> ww.bass_clarinet() -> master
track bn = q -> ww.bassoon_reed(warmth = 67%) -> master
"#,
    )
    .unwrap();
    let ws = compile_target(&path).unwrap_or_else(|e| panic!("{e:#?}"));
    let value = |path: &str, slot: usize| {
        let d = ws.topology.devices.iter().find(|d| d.path == path).unwrap();
        assert_eq!(d.spec.type_id, wind::TYPE_ID);
        assert!(d.patch.is_none());
        d.param_values[slot].1
    };
    for (profile, track) in ["fl", "ob", "cl", "bc", "bn"].iter().enumerate() {
        assert_eq!(
            value(&format!("{track}.instrument"), wind::PROFILE),
            profile as f32
        );
    }
    assert_eq!(value("fl.instrument", wind::AIR), 0.12);
    assert_eq!(value("fl.instrument", wind::VIBRATO_RATE), 4.8);
    assert_eq!(value("ob.instrument", wind::FORMANT), 1700.);
    assert_eq!(value("cl.instrument", wind::CUTOFF), 3200.);
    assert_eq!(value("bn.instrument", wind::WARMTH), 0.67);
}

#[test]
fn woodwind_rejects_unknown_profiles_and_polyphonic_overrides() {
    for setting in ["profile = \"violin\"", "profile = 5", "voice_mode = Poly"] {
        let body = format!("track w = q -> synth.woodwind({setting}) -> master\n");
        let diagnostics = errors(&body);
        let key = setting.split_whitespace().next().unwrap();
        assert!(
            diagnostics.iter().any(|d| d.message.contains(key)),
            "{diagnostics:#?}"
        );
    }
}
