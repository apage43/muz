#![allow(non_snake_case)]
//! Regression tests for modules, spine scoping, single-file checks,
//! namespace isolation, shadowing, source-only parts, and ambiguous
//! `<track>.gain` automation targets.

use muz_score::{CompiledWorkspace, PitchSpec, ScoreEvent, compile_source_str, compile_target};
use muz_types::{CANONICAL_PPQ, DiagCode, Diagnostic};
use std::path::Path;

const BEAT: i64 = CANONICAL_PPQ;

fn write(dir: &Path, rel: &str, text: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn compile_str(src: &str) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
    compile_source_str("probe.mz", src)
}

fn notes(ws: &CompiledWorkspace, part: &str) -> Vec<(f64, Vec<i32>)> {
    ws.parts[part]
        .score
        .events
        .iter()
        .map(|ScoreEvent::Voicing { at, tones, .. }| {
            let pitches = tones
                .iter()
                .map(|t| match &t.pitch {
                    PitchSpec::Midi(m) => *m as i32,
                    other => panic!("unexpected pitch {other:?}"),
                })
                .collect();
            (at.0 as f64 / BEAT as f64, pitches)
        })
        .collect()
}

// ============================================================================
// 1. Single-file checks resolve sibling routing, sidechain, automation,
//    check, and patch targets across a spine piece.
// ============================================================================

#[test]
fn single_file_check_resolves_sibling_bus_sidechain_automation_mute_and_check_targets() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "spine.mz",
        r#"piece multi_check
meter 4/4
tempo 120bpm
key C major
form verse:2 chorus:2
harmony verse = | C | G |
harmony chorus = | Am | F |
"#,
    );
    write(
        dir.path(),
        "drums.mz",
        r#"part drum_kit in verse : Drums {
  drums {
    | kick: x . . . x . . . | * 2
  }
}
track drums = drum_kit -> kit({ kick: synth.studio() }) -> drum_bus
"#,
    );
    write(
        dir.path(),
        "bass.mz",
        r#"use "std/mix.mz" as mix
part bass_part in verse : Mono {
  score { | c2:w | g1:w | }
}
track bass_trk = bass_part -> synth.studio()
  -> [mix.eq(freq = 120Hz, gain_db = 0dB), mix.duck(key = drums.kick)]
  -> bass_bus
"#,
    );
    write(
        dir.path(),
        "mix.mz",
        r#"use "std/mix.mz" as mix
bus drum_bus = [fx.gain(gain_db = 0dB)] -> master
bus bass_bus = [mix.duck(key = drums), mix.dyn_eq(freq = 80Hz, key = drums.kick)] -> master
automate bass_trk.gain_db in verse: -6dB -> -2dB
automate bass_trk.eq.gain_db in chorus: 0dB -> 3dB
automate drum_bus.gain_db: -1dB -> 0dB
mute [drums] during window(0beats, 2beats)
check bass_trk: lufs(-24LUFS .. -6LUFS)
check bass_part: range(C1 .. C4)
check bass_bus: true_peak(< -1dBTP)
"#,
    );

    // Whole directory compiles cleanly with zero warnings.
    let full = compile_target(dir.path()).expect("directory compile succeeds");
    assert!(full.warnings.is_empty(), "{:?}", full.warnings);

    // Single-file check of each part and mix file resolves sibling targets cleanly.
    for file in ["drums.mz", "bass.mz", "mix.mz"] {
        let ws = compile_target(&dir.path().join(file))
            .unwrap_or_else(|e| panic!("single-file check of {file} failed: {e:#?}"));
        assert!(
            ws.warnings.is_empty(),
            "unexpected warnings for {file}: {:?}",
            ws.warnings
        );
    }

    // Sibling-only check targets are validated statically and excluded from
    // `topology.gates` during partial compiles so `muz-gates` does not warn.
    let mix_ws = compile_target(&dir.path().join("mix.mz")).unwrap();
    let gate_targets: Vec<&str> = mix_ws
        .topology
        .gates
        .iter()
        .map(|g| g.target.as_str())
        .collect();
    assert_eq!(gate_targets, vec!["bass_bus"]);

    // Genuine typos in single-file checks still fail with the right errors.
    write(
        dir.path(),
        "bad_bus.mz",
        "part p in verse : Poly { score { | c4:w | * 2 } }\n\
         track p = p -> synth.studio() -> nonexistent_bus\n",
    );
    let err = compile_target(&dir.path().join("bad_bus.mz")).unwrap_err();
    assert!(err.iter().any(|d| d.code == DiagCode::E0320), "{err:#?}");

    write(
        dir.path(),
        "bad_sc.mz",
        "bus b = [fx.comp(sidechain = \"ghost_track\")] -> master\n",
    );
    let err = compile_target(&dir.path().join("bad_sc.mz")).unwrap_err();
    assert!(err.iter().any(|d| d.code == DiagCode::E0307), "{err:#?}");

    write(
        dir.path(),
        "bad_auto.mz",
        "automate ghost_track.gain_db: -6dB -> 0dB\n",
    );
    let err = compile_target(&dir.path().join("bad_auto.mz")).unwrap_err();
    assert!(err.iter().any(|d| d.code == DiagCode::E0305), "{err:#?}");

    write(
        dir.path(),
        "bad_auto_sec.mz",
        "automate bass_trk.gain_db in bogus_section: -6dB -> 0dB\n",
    );
    let err = compile_target(&dir.path().join("bad_auto_sec.mz")).unwrap_err();
    assert!(err.iter().any(|d| d.code == DiagCode::E0343), "{err:#?}");

    write(
        dir.path(),
        "bad_check.mz",
        "check ghost_track: lufs(-20LUFS .. -10LUFS)\n",
    );
    let err = compile_target(&dir.path().join("bad_check.mz")).unwrap_err();
    assert!(err.iter().any(|d| d.code == DiagCode::E0419), "{err:#?}");
}

#[test]
fn single_file_and_directory_checks_require_an_explicit_sibling_patch_import() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "spine.mz",
        "piece patch_routing\nmeter 4/4\ntempo 120bpm\nform a:1\n",
    );
    // `a_routing.mz` sorts BEFORE `z_lead.mz` to verify order-independence.
    write(
        dir.path(),
        "a_routing.mz",
        "track lead_trk = lead_part -> lead_voice(cutoff = 900Hz) -> master\n",
    );
    write(
        dir.path(),
        "z_lead.mz",
        r#"let rel_time = 150ms
patch lead_voice(cutoff: Freq = 1200Hz) : Instrument {
  node e = env.adsr(5ms, 20ms, 60%, rel_time)
  node o = filter.svf_lp(osc.saw(note.freq), cutoff)
  out stereo(o * e)
}
part lead_part in a : Poly {
  score { | c4:w | }
}
"#,
    );

    let routing = dir.path().join("a_routing.mz");
    for target in [routing.as_path(), dir.path()] {
        let errors = compile_target(target).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|d| d.code == DiagCode::E0320 && d.message.contains("use \"./z_lead.mz\"")),
            "{errors:#?}"
        );
    }
    write(dir.path(), "other.mz", "fn lead_voice(x) = x\n");
    for target in [routing.as_path(), dir.path()] {
        let errors = compile_target(target).unwrap_err();
        assert!(
            errors.iter().any(|d| d.code == DiagCode::E0368
                && d.message.contains("other.mz")
                && d.message.contains("z_lead.mz")
                && d.message.contains("use ")),
            "{errors:#?}"
        );
    }
    write(
        dir.path(),
        "a_routing.mz",
        &format!(
            "use \"./z_lead.mz\"\n{}",
            std::fs::read_to_string(&routing).unwrap()
        ),
    );
    write(
        dir.path(),
        "other.mz",
        "part bed in a : Poly { score { | d4:w | } }\ntrack spare = bed -> synth.studio() -> master\n",
    );
    write(dir.path(), "scratch/broken.mz", "fn oops(\n");
    let single = compile_target(&dir.path().join("a_routing.mz"))
        .expect("single-file check resolves sibling patch and part");
    assert!(single.warnings.is_empty(), "{:?}", single.warnings);
    assert_eq!(single.topology.tracks.len(), 1);

    assert_eq!(single.source.membership.files.len(), 3);
    assert!(single.source.membership.assumed_tracks.contains("spare"));
    assert!(
        single
            .source
            .membership
            .files
            .iter()
            .any(|f| f.role == muz_score::SourceRole::Import && f.imported_by == [routing.clone()])
    );
    // Full directory compile includes both routed tracks.
    let full = compile_target(dir.path()).expect("directory compile succeeds");
    assert!(full.warnings.is_empty(), "{:?}", full.warnings);
    assert_eq!(full.topology.tracks.len(), 2);
    assert_eq!(notes(&full, "lead_part").len(), 1);
}

// ============================================================================
// 2. Aliased import namespace isolation (`E0367`) and shadowed track refs (`E0327`).
// ============================================================================

#[test]
fn aliased_imports_keep_own_namespace_without_colliding_with_spine_or_parts() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "shared/ext_helper.mz",
        r#"let table = [10, 20]
fn lead(x) = x + 1
patch voice_a(rel: Time = 120ms) : Instrument {
  node e = env.adsr(5ms, 10ms, 50%, rel)
  out stereo(osc.sine(note.freq) * e)
}
"#,
    );
    write(
        dir.path(),
        "piece/spine.mz",
        r#"piece ns_test
meter 4/4
tempo 120bpm
form a:1
let table = [1, 2, 3]
fn helper_fn(x) = x * 2
patch voice_a(rel: Time = 80ms) : Instrument {
  node e = env.adsr(5ms, 10ms, 50%, rel)
  out stereo(osc.saw(note.freq) * e)
}
"#,
    );
    // Helper sitting right inside the piece directory, imported under an alias.
    write(
        dir.path(),
        "piece/local_helper.mz",
        r#"let table = [9, 8]
fn helper_fn(x) = x + 100
fn lead(x) = x * 10
patch voice_a(rel: Time = 200ms) : Instrument {
  node e = env.adsr(5ms, 10ms, 50%, rel)
  out stereo(osc.tri(note.freq) * e)
}
"#,
    );
    write(
        dir.path(),
        "piece/lead.mz",
        r#"use "./local_helper.mz" as lh
use "../shared/ext_helper.mz" as eh

part lead in a : Poly {
  score { | c4:w | }
}
track lead_trk = lead -> lh.voice_a() -> master
track ext_trk = lead -> eh.voice_a() -> master
track spine_trk = lead -> voice_a() -> master
check table == [1, 2, 3]
check lh.table == [9, 8]
check eh.table == [10, 20]
check helper_fn(5) == 10
check lh.helper_fn(5) == 105
check lh.lead(4) == 40
check eh.lead(4) == 5
"#,
    );

    let single = compile_target(&dir.path().join("piece/lead.mz"))
        .expect("single-file compile has no E0367 collision with aliased helpers");
    assert!(
        single.check_assertions.iter().all(|a| a.passed),
        "{:#?}",
        single.check_assertions
    );
    assert!(single.warnings.is_empty(), "{:?}", single.warnings);

    let full = compile_target(&dir.path().join("piece"))
        .expect("directory compile has no E0367 collision with aliased helpers");
    assert!(
        full.check_assertions.iter().all(|a| a.passed),
        "{:#?}",
        full.check_assertions
    );
    assert!(full.warnings.is_empty(), "{:?}", full.warnings);
}

#[test]
fn tracks_and_buses_namespaces_reference_tracks_shadowed_by_local_lets() {
    let single_dir = tempfile::tempdir().unwrap();
    write(
        single_dir.path(),
        "piece.mz",
        r#"piece shadowed_routes
use "std/mix.mz" as mix
meter 4/4
tempo 120bpm
form a:1

let kick = synth.studio()
let drums = kit({ kick: synth.studio() })
let drum_bus = -2dB

part kick_part in a : Mono { score { | c2:w | } }
part drum_part in a : Drums { drums { | kick: x . . . | } }
part bass_part in a : Mono { score { | c2:w | } }

bus drum_bus = [fx.gain(gain_db = drum_bus)] -> master
track kick = kick_part -> kick -> drum_bus
track drums = drum_part -> drums -> drum_bus
track bass = bass_part -> synth.studio()
  -> [
    fx.comp(sidechain = tracks.kick @ -6dB),
    mix.duck(key = tracks.drums.kick),
    fx.comp(sidechain = buses.drum_bus),
  ]
  -> master
"#,
    );
    let ws = compile_target(&single_dir.path().join("piece.mz"))
        .expect("tracks.* and buses.* bypass local let shadowing without E0327");

    let sc_edges: Vec<_> = ws
        .topology
        .edges
        .iter()
        .filter(|e| e.is_sidechain)
        .collect();
    assert_eq!(
        sc_edges.len(),
        3,
        "expected 3 sidechain edges: {sc_edges:?}"
    );
    assert!(sc_edges.iter().any(|e| (e.gain_db - (-6.0)).abs() < 1e-4));

    // Also verify `<alias>.tracks.<name>` and `<alias>.buses.<name>` across modules.
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "spine.mz",
        "piece mod_tracks\nmeter 4/4\ntempo 120bpm\nform a:1\n",
    );
    write(
        dir.path(),
        "drums.mz",
        r#"let kick = synth.studio()
part kick_p in a : Mono { score { | c2:w | } }
bus drum_bus = [fx.gain(gain_db = 0dB)] -> master
track kick = kick_p -> kick -> drum_bus
"#,
    );
    write(
        dir.path(),
        "bass.mz",
        r#"use "std/mix.mz" as mix
use "./drums.mz" as d
part bass_p in a : Mono { score { | c2:w | } }
track bass = bass_p -> synth.studio()
  -> [mix.duck(key = d.tracks.kick), fx.comp(sidechain = d.buses.drum_bus)]
  -> master
"#,
    );
    let ws = compile_target(&dir.path().join("bass.mz"))
        .expect("d.tracks.kick and d.buses.drum_bus resolve shadowed track/bus");
    assert_eq!(
        ws.topology.edges.iter().filter(|e| e.is_sidechain).count(),
        2
    );
}

// ============================================================================
// 3. Implicit spine binding across standalone imports & leftover sibling files.
// ============================================================================

#[test]
fn library_only_imports_beside_spine_do_not_pull_in_neighboring_spine() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "piece/spine.mz",
        "piece main_piece\nmeter 3/4\ntempo 140bpm\nform a:4\nlet spine_only = 7\n",
    );
    write(
        dir.path(),
        "piece/helper.mz",
        "let level = -6dB\nfn doubled(x) = x * 2\n",
    );
    // Standalone bench in another directory importing `piece/helper.mz`.
    write(
        dir.path(),
        "bench/test_helper.mz",
        r#"piece bench
meter 4/4
tempo 100bpm
form x:2
use "../piece/helper.mz" as h
check h.doubled(21) == 42
check h.level == -6dB
"#,
    );
    let ws = compile_target(&dir.path().join("bench/test_helper.mz"))
        .expect("standalone bench importing helper next to spine compiles without E0384");
    assert!(ws.check_assertions.iter().all(|a| a.passed));
    assert!(ws.warnings.is_empty(), "{:?}", ws.warnings);

    // Standalone bench sitting IN the same directory as `spine.mz`.
    write(
        dir.path(),
        "piece/bench_local.mz",
        r#"piece local_bench
meter 4/4
tempo 100bpm
form x:1
use "./helper.mz" as h
check h.doubled(3) == 6
"#,
    );
    let ws = compile_target(&dir.path().join("piece/bench_local.mz"))
        .expect("standalone bench next to spine compiles without E0384");
    assert!(ws.check_assertions.iter().all(|a| a.passed));
    assert!(ws.warnings.is_empty(), "{:?}", ws.warnings);
}

#[test]
fn part_imported_from_outside_its_spine_dir_retains_implicit_spine_names() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "piece/spine.mz",
        "piece origin\nmeter 4/4\ntempo 130bpm\nform a:2\n\
         let motif = score { | c4:q d4 e4 f4 | }\n",
    );
    write(
        dir.path(),
        "piece/lead.mz",
        "part lead in a : Poly = motif\n",
    );
    write(
        dir.path(),
        "bench/probe.mz",
        r#"piece probe
meter 4/4
tempo 95bpm
form a:2
use "../piece/lead.mz" as src
part echo in a : Poly = src.lead.transpose(12st)
track t = echo -> synth.studio() -> master
"#,
    );
    let ws = compile_target(&dir.path().join("bench/probe.mz"))
        .expect("imported part retains implicit spine names without E0384");
    assert_eq!(
        notes(&ws, "echo"),
        vec![
            (0.0, vec![72]),
            (1.0, vec![74]),
            (2.0, vec![76]),
            (3.0, vec![77]),
        ]
    );
    // Probe kept its own tempo (95 bpm), not origin's 130 bpm.
    assert_eq!(
        ws.topology.spine.sections[0].tempo,
        muz_types::TempoCurve::ConstantBpm(95.0)
    );
}

#[test]
fn bench_importing_a_spine_keeps_its_form_when_the_part_reads_a_shared_let() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let spine = "piece p\nmeter 4/4\ntempo 90bpm\nform a:2 b:2\nlet END = 16\n";
    let part = "part x : Poly = seq([rest(at(\"b\", 1, 1)), note(c4, END * 1beats - 8beats)])\n\
                track t = x -> synth.studio() -> master\n";
    write(root, "spine.mz", spine);
    write(root, "x.mz", part);
    let alone = compile_target(&root.join("x.mz")).expect("the part beside its spine");
    for (i, uses) in [
        "use \"../spine.mz\"\nuse \"../x.mz\"\n",
        "use \"../x.mz\"\nuse \"../spine.mz\"\n",
        "use \"../spine.mz\" as sp\nuse \"../x.mz\"\n",
    ]
    .into_iter()
    .enumerate()
    {
        let file = format!("bench/b{i}.mz");
        write(root, &file, uses);
        let ws = compile_target(&root.join(&file)).unwrap_or_else(|d| panic!("{uses}: {d:?}"));
        assert_eq!(notes(&ws, "x"), notes(&alone, "x"));
        assert_eq!(ws.topology.spine, alone.topology.spine);
        // The desk recompiles the captured sources; it must see the same form.
        let again = muz_score::CompileSession::default()
            .compile_image(&ws.source.image())
            .expect("the source image compiles");
        assert_eq!(again.topology.spine, alone.topology.spine);
    }
    // A bench beside the spine with a header of its own keeps its own form.
    write(
        root,
        "own.mz",
        "piece own\nform b:8\nuse \"./spine.mz\"\nuse \"./x.mz\"\n",
    );
    let ws = compile_target(&root.join("own.mz")).expect("its own form");
    assert_eq!(ws.topology.spine.sections.len(), 1);
}

#[test]
fn standalone_implicit_clock_warns_once_per_provider_and_keeps_measured_length() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "spine.mz",
        "piece origin\ntempo 100bpm\nform a:100\nlet pitch = c4\n",
    );
    write(
        root,
        "lead.mz",
        "part lead : Poly = note(pitch, 400beats)\n",
    );
    let path = root.join("bench/probe.mz");
    let direct = r#"use "../spine.mz" as upstream"#;
    let indirect = r#"use "../lead.mz" as src"#;
    for (uses, primary) in [
        (indirect.to_owned(), indirect),
        (format!("{indirect}\n{direct}"), direct),
        (format!("{direct}\n{indirect}"), direct),
    ] {
        let text = format!(
            "piece probe\n{uses}\npart echo : Poly = src.lead\ntrack out_line = echo -> synth.studio() -> master\n"
        );
        write(root, "bench/probe.mz", &text);
        let ws = compile_target(&path).unwrap();
        let warnings: Vec<_> = ws
            .warnings
            .iter()
            .filter(|w| w.code == DiagCode::W0322)
            .collect();
        assert_eq!(warnings.len(), 1, "{:?}", ws.warnings);
        let warning = warnings[0];
        assert_eq!(Path::new(&warning.file), path);
        assert_eq!(
            &text[warning.span.start as usize..warning.span.end as usize],
            primary
        );
        for needle in ["../spine.mz", "100 BPM", "120 BPM"] {
            assert!(warning.message.contains(needle), "{warning:?}");
        }
        let spine = &ws.topology.spine;
        let end = spine.sections.last().unwrap().span.end;
        assert_eq!(end.0, 400 * BEAT);
        assert_eq!(spine.ticks_to_seconds(end).0, 200.0);
    }
}

#[test]
fn imported_timing_only_warns_for_implicit_conflicting_fields() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let path = root.join("bench/probe.mz");
    let probe = r#"use "../clock.mz" as clock
part lead : Poly = note(clock.pitch, 4beats)
track line = lead -> synth.studio() -> master
"#;
    for (foreign, local, tempo, meter) in [
        ("tempo 100bpm\nmeter 3/4", "piece probe", true, true),
        ("tempo 100bpm\nmeter 3/4", "tempo 120bpm", false, true),
        ("tempo 100bpm\nmeter 3/4", "meter 4/4", true, false),
        (
            "tempo 100bpm\nmeter 3/4",
            "tempo 95bpm\nmeter 4/4",
            false,
            false,
        ),
        ("tempo 120bpm\nmeter 4/4", "piece probe", false, false),
        ("tempo ramp(120bpm -> 120bpm)", "piece probe", false, false),
        ("tempo ramp(120bpm -> 90bpm)", "piece probe", true, false),
        (
            "tempo 120bpm, a: 90bpm\nmeter 4/4, a: 3/4",
            "piece probe",
            true,
            true,
        ),
        // With no local header the imported clock really is adopted.
        ("tempo 100bpm", "", false, false),
    ] {
        write(
            root,
            "clock.mz",
            &format!("{foreign}\nform a:1\nlet pitch = c4\n"),
        );
        write(root, "bench/probe.mz", &format!("{local}\n{probe}"));
        let ws = compile_target(&path).unwrap();
        let warnings: Vec<_> = ws
            .warnings
            .iter()
            .filter(|w| w.code == DiagCode::W0322)
            .collect();
        assert_eq!(
            warnings.len(),
            usize::from(tempo || meter),
            "{foreign}, {local}: {warnings:?}"
        );
        if let Some(w) = warnings.first() {
            assert_eq!(w.message.contains("120 BPM"), tempo, "{w:?}");
            assert_eq!(w.message.contains("4/4"), meter, "{w:?}");
        }
        if local.is_empty() {
            assert_eq!(
                ws.topology.spine.sections[0].tempo,
                muz_types::TempoCurve::ConstantBpm(100.0)
            );
        }
    }
    write(root, "bench/spine.mz", "tempo 90bpm\nform a:1\n");
    let ws = compile_target(&path).unwrap();
    assert_eq!(
        ws.topology.spine.sections[0].tempo,
        muz_types::TempoCurve::ConstantBpm(90.0)
    );
    assert!(!ws.warnings.iter().any(|w| w.code == DiagCode::W0322));
}

#[test]
fn directory_compile_distinguishes_qualified_and_redundant_spine_imports() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "spine.mz",
        "piece tidy\nmeter 4/4\ntempo 120bpm\nform a:1\nlet base = 1\n",
    );
    write(
        dir.path(),
        "lead.mz",
        "use \"./spine.mz\" as sp\npart lead in a : Poly { score { | c4:w | } }\n\
         track t = lead -> synth.studio() -> master\ncheck sp.base == 1\n",
    );
    write(dir.path(), "leftover.mz", "let forgotten = 99\n");

    let ws = compile_target(dir.path()).expect("directory compile succeeds with warnings");
    assert!(
        ws.warnings
            .iter()
            .any(|w| w.code == DiagCode::W0318 && w.message.contains("leftover.mz")),
        "expected W0318 for unreferenced sibling file, got: {:?}",
        ws.warnings
    );
    assert!(!ws.warnings.iter().any(|w| w.code == DiagCode::W0319));

    let lead = "part lead in a : Poly { score { | c4:w | } }\ntrack t = lead -> synth.studio() -> master\n";
    write(
        dir.path(),
        "lead.mz",
        &format!("{lead}check sp.base == 1\n"),
    );
    let errors = compile_target(dir.path()).expect_err("sp is not implicitly bound");
    assert!(
        errors.iter().any(|e| e.code == DiagCode::E0320),
        "{errors:?}"
    );

    for suffix in ["", " as sp", " as sp\nfn identity(sp) = sp"] {
        write(
            dir.path(),
            "lead.mz",
            &format!("use \"./spine.mz\"{suffix}\n{lead}check base == 1\n"),
        );
        let ws = compile_target(dir.path()).expect("implicit spine supplies base");
        assert_eq!(
            ws.warnings
                .iter()
                .filter(|w| w.code == DiagCode::W0319)
                .count(),
            1,
            "{suffix}: {:?}",
            ws.warnings
        );
    }

    // Import the sibling and read the implicit declaration directly.
    write(
        dir.path(),
        "lead.mz",
        "use \"./leftover.mz\" as lv\npart lead in a : Poly { score { | c4:w | } }\n\
         track t = lead -> synth.studio() -> master\ncheck lv.forgotten == 99\ncheck base == 1\n",
    );
    let ws = compile_target(dir.path()).expect("clean directory compiles");
    assert!(ws.warnings.is_empty(), "{:?}", ws.warnings);
}

// ============================================================================
// 4. Prevent silent spine shadowing of core builtins (`W0320`).
// ============================================================================

#[test]
fn spine_shadowing_core_builtin_warns_and_annotates_call_errors() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "spine.mz",
        "piece shadow_builtin\nmeter 4/4\ntempo 120bpm\nform a:1\n\
         fn range(lo, hi) = [lo, hi]\n",
    );
    write(
        dir.path(),
        "ok_part.mz",
        "part p in a : Poly { score { | c4:w | } }\n\
         track t = p -> synth.studio() -> master\n\
         check range(1, 2) == [1, 2]\n",
    );

    let ws = compile_target(&dir.path().join("ok_part.mz")).expect("compiles with warning");
    assert!(
        ws.warnings
            .iter()
            .any(|w| w.code == DiagCode::W0320 && w.message.contains("`range`")),
        "expected W0320 on spine.mz shadowing `range`, got: {:?}",
        ws.warnings
    );

    // When a part calls the 3-arg builtin `range(0, 8, 2)`, the arity error
    // explicitly identifies the shadowing declaration in `spine.mz`.
    write(
        dir.path(),
        "bad_part.mz",
        "let xs = range(0, 8, 2)\npart p in a : Poly { score { | c4:w | } }\n",
    );
    let errs = compile_target(&dir.path().join("bad_part.mz")).unwrap_err();
    assert!(
        errs.iter().any(|d| d.code == DiagCode::E0325
            && d.message.contains("shadowed by")
            && d.message.contains("spine.mz")),
        "expected E0325 mentioning spine.mz shadowing, got: {errs:#?}"
    );
}

// ============================================================================
// 5. Source-only pattern parts & `W0312` unplayed-part warnings.
// ============================================================================

#[test]
fn source_only_and_derived_parts_omit_w0312() {
    let ws = compile_str(
        r#"piece split_parts
meter 4/4
tempo 120bpm
form a:1

part full_chord in a : Poly {
  score { | [c3 e4 g4]:w | }
}
part _sketch_source in a : Poly {
  score { | d4:w | }
}
let low_notes = filter_notes(full_chord, fn(n) => n.pitch < C4)
part low_part in a : Mono = low_notes
part high_part in a : Poly = filter_notes(full_chord, fn(n) => n.pitch >= C4)
part truly_unused in a : Poly {
  score { | f4:w | }
}

track low_trk = low_part -> synth.studio() -> master
track high_trk = high_part -> synth.studio() -> master
"#,
    )
    .expect("compiles");

    let unrouted: Vec<&str> = ws
        .warnings
        .iter()
        .filter(|w| w.code == DiagCode::W0312)
        .map(|w| w.message.as_str())
        .collect();
    assert_eq!(
        unrouted.len(),
        1,
        "expected only truly_unused: {unrouted:?}"
    );
    assert!(unrouted[0].contains("`truly_unused`"), "{unrouted:?}");

    // Consuming a source part through an aliased import also omits `W0312`.
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "spine.mz",
        "piece alias_part\nmeter 4/4\ntempo 120bpm\nform a:1\n",
    );
    write(
        dir.path(),
        "source.mz",
        "part shared_src in a : Poly { score { | c4:h e4:h | } }\n",
    );
    write(
        dir.path(),
        "derived.mz",
        "use \"./source.mz\" as s\n\
         part derived in a : Poly = s.shared_src.transpose(12st)\n\
         track t = derived -> synth.studio() -> master\n",
    );
    let ws = compile_target(dir.path()).expect("compiles");
    assert!(
        !ws.warnings.iter().any(|w| w.code == DiagCode::W0312),
        "unexpected W0312: {:?}",
        ws.warnings
    );
    assert_eq!(
        notes(&ws, "derived"),
        vec![(0.0, vec![72]), (2.0, vec![76])]
    );
}

// ============================================================================
// 6. Ambiguous `<track>.gain` automation target warning (`W0321`).
// ============================================================================

#[test]
fn ambiguous_track_or_bus_gain_automation_emits_w0321_only_when_gain_insert_present() {
    let single_dir = tempfile::tempdir().unwrap();
    write(
        single_dir.path(),
        "piece.mz",
        r#"piece gain_ambig
use "std/mix.mz" as mix
meter 4/4
tempo 120bpm
form a:1

part p in a : Poly { score { | c4:w | } }
bus master = [mix.gain(gain_db = 0dB)]
track with_ins = p -> synth.studio() -> [mix.gain(gain_db = 0dB)] -> master
track no_ins = p -> synth.studio() -> master

automate with_ins.gain: -6dB -> 0dB
automate with_ins.gain_db: -6dB -> 0dB
automate with_ins.gain.gain_db: -3dB -> 0dB
automate no_ins.gain: -6dB -> 0dB
automate master.gain: -2dB -> 0dB
"#,
    );
    let ws = compile_target(&single_dir.path().join("piece.mz")).expect("compiles");

    let ambig: Vec<&str> = ws
        .warnings
        .iter()
        .filter(|w| w.code == DiagCode::W0321)
        .map(|w| w.message.as_str())
        .collect();
    assert_eq!(
        ambig.len(),
        2,
        "expected W0321 for with_ins.gain and master.gain only: {ambig:?}"
    );
    assert!(
        ambig
            .iter()
            .any(|m| m.contains("with_ins.gain_db") && m.contains("with_ins.gain.gain_db")),
        "{ambig:?}"
    );
    assert!(
        ambig
            .iter()
            .any(|m| m.contains("master.gain_db") && m.contains("master.gain.gain_db")),
        "{ambig:?}"
    );

    // Single-file check of `mix.mz` also emits W0321 when sibling `lead.mz`
    // declares a `gain` insert on `lead_trk`.
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "spine.mz",
        "piece sib_gain\nmeter 4/4\ntempo 120bpm\nform a:1\n",
    );
    write(
        dir.path(),
        "lead.mz",
        "use \"std/mix.mz\" as mix\n\
         part p in a : Poly { score { | c4:w | } }\n\
         track lead_trk = p -> synth.studio() -> [mix.gain(gain_db = 0dB)] -> master\n",
    );
    write(
        dir.path(),
        "mix.mz",
        "automate lead_trk.gain: -6dB -> 0dB\n",
    );
    let ws = compile_target(&dir.path().join("mix.mz")).expect("single-file mix check succeeds");
    assert!(
        ws.warnings.iter().any(|w| w.code == DiagCode::W0321
            && w.message.contains("lead_trk.gain_db")
            && w.message.contains("lead_trk.gain.gain_db")),
        "expected W0321 in single-file check, got: {:?}",
        ws.warnings
    );
}

#[test]
fn imports_select_executable_code_even_with_duplicate_or_unfinished_neighbors() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "spine.mz",
        "piece probe\nmeter 4/4\ntempo 120bpm\nform a:1\nlet common = 12\n",
    );
    for file in ["first.mz", "copy.mz"] {
        write(root, file, "fn adjust(x) = x + 1\n");
    }
    write(root, "unfinished.mz", "fn adjust(\n");
    let path = root.join("part.mz");
    let mut session = muz_score::CompileSession::new();
    write(root, "part.mz", "check adjust(common) == 13\n");
    let errors = session.compile_target(&path).unwrap_err();
    let diag = errors.iter().find(|d| d.code == DiagCode::E0368).unwrap();
    assert!(diag.message.contains("copy.mz") && diag.message.contains("first.mz"));
    assert!(!diag.message.contains("unfinished.mz"));
    for provider in ["copy.mz", "first.mz"] {
        write(
            root,
            "part.mz",
            &format!("use \"./{provider}\"\ncheck adjust(common) == 13\n"),
        );
        let warm = session.compile_target(&path).unwrap();
        assert_eq!(
            warm.source.membership,
            compile_target(&path).unwrap().source.membership
        );
        assert!(warm.check_assertions.iter().all(|a| a.passed));
        assert_eq!(warm.source.loaded_files.len(), 3);
        assert!(
            warm.source
                .loaded_files
                .iter()
                .any(|p| p.ends_with(provider))
        );
    }
}
