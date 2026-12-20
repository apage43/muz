#![allow(non_snake_case)]

use muz_perform::{PerformancePlan, planned_events};
use muz_score::compile_source_str;
use muz_types::GestureKind;

const HEAD: &str = "piece plans\nmeter 4/4\ntempo 120bpm\nform a:1\n";
const TRACKS: [&str; 3] = [
    "track keys = lead -> synth.studio() -> master",
    "track arco = lead -> synth.string_instrument() -> master",
    "track doubled = lead -> synth.string_instrument() -> master",
];

#[test]
fn layers_share_equal_decisions_in_either_track_order() {
    let inspect = |tracks: [&str; 3]| {
        let source = format!(
            "{HEAD}part lead in a : Poly {{
  score {{ | g4:q g4:q a4:h | }}
  with vibrato(5Hz, 20c, 30ms), vibrato(6Hz, 30c, 10ms)
}}\n{}\n",
            tracks.join("\n")
        );
        let ws = compile_source_str("test.mz", &source).unwrap();
        let plan = PerformancePlan::new(&ws, &ws.topology);
        assert_eq!(plan.lowering_count(), 0);
        let errors = planned_events(&plan)
            .into_iter()
            .map(|e| e.diagnostic)
            .collect::<Vec<_>>();
        assert!(!errors.is_empty());
        assert_eq!(plan.lowering_count(), 2);
        let keys = plan.track("keys").unwrap();
        let arco = plan.track("arco").unwrap();
        assert_eq!(keys.name(), "lead/generic");
        assert_eq!(arco.name(), "lead/violin/1");
        assert!(std::ptr::eq(keys.written(), arco.written()));
        let ordinary = keys.performed().unwrap();
        let bowed = arco.performed().unwrap();
        assert!(std::ptr::eq(
            ordinary,
            plan.generic("lead").unwrap().performed().unwrap()
        ));
        assert!(std::ptr::eq(
            bowed,
            plan.track("doubled").unwrap().performed().unwrap()
        ));
        assert_eq!(ordinary.tones, bowed.tones);
        assert_ne!(ordinary.tones[0].tone_id, ordinary.tones[1].tone_id);
        assert!(ordinary.string_plan.is_none());
        assert_eq!(bowed.string_plan.as_ref().unwrap().notes.len(), 3);
        assert!(
            ordinary
                .extra_gestures
                .iter()
                .any(|(_, g)| matches!(g, GestureKind::PitchBend { .. }))
        );
        assert!(
            !bowed
                .extra_gestures
                .iter()
                .any(|(_, g)| matches!(g, GestureKind::PitchBend { .. }))
        );
        assert_eq!(plan.lowering_count(), 2);
        (ordinary.clone(), bowed.clone(), errors)
    };
    let mut reversed = TRACKS;
    reversed.reverse();
    assert_eq!(inspect(TRACKS), inspect(reversed));
}

#[test]
fn allocation_explains_held_voice_stealing() {
    let src = format!(
        "{HEAD}part lead in a : Poly = chord([C3,D3,E3,F3,G3,A3,B3,C4,D4,E4,F4,G4,A4,B4,C5,D5,E5], 4beats)\n"
    );
    let ws = compile_source_str("steal.mz", &src).unwrap();
    let plan = PerformancePlan::new(&ws, &ws.topology);
    let r = plan.generic("lead").unwrap();
    assert_eq!(r.policy().max_voices, 16);
    let p = r.performed().unwrap();
    assert_eq!(p.stolen.len(), 1);
    let steal = p.stolen[0];
    assert!(steal.held);
    assert_eq!(steal.by, p.tones[16].tone_id);
    assert_eq!(steal.at, p.tones[16].onset);
    assert_eq!(steal.slot, p.allocations[16].0);
    assert_eq!(steal.tone_id, p.tones[steal.slot as usize].tone_id);
}

#[test]
fn woodwind_steals_only_on_its_own_layer_and_preserves_slurs() {
    let src = format!(
        "{HEAD}part lead in a : Poly {{\n score {{ | (g4:q a4:q) [c5 e5]:h | }}\n}}\n\
         track keys = lead -> synth.studio() -> master\n\
         track wind = lead -> synth.woodwind(profile = \"clarinet\") -> master\n"
    );
    let ws = compile_source_str("layers.mz", &src).unwrap();
    let plan = PerformancePlan::new(&ws, &ws.topology);
    let wind = plan.track("wind").unwrap().performed().unwrap();
    let keys = plan.track("keys").unwrap().performed().unwrap();
    assert_eq!(
        wind.allocations,
        [(0, false), (0, true), (0, false), (0, false)]
    );
    assert_eq!(wind.stolen.len(), 1);
    assert!(wind.stolen[0].held);
    assert_eq!(wind.stolen[0].tone_id, wind.tones[2].tone_id);
    assert_eq!(wind.stolen[0].by, wind.tones[3].tone_id);
    assert!(keys.stolen.is_empty());
    assert_ne!(keys.allocations[2].0, keys.allocations[3].0);
}

#[test]
fn siblings_ties_and_syllables_keep_their_own_identity() {
    for (notes, modifiers, tied) in [
        ("[g3~ d4~]:h [g3 d4]:h", "", true),
        (
            "[g3 d4 a4]:h e5:h",
            "with strum(down 10ms), accent_bar_start(20%)",
            false,
        ),
    ] {
        let inspect = |tracks: [&str; 3]| {
            let src = format!(
                "{HEAD}part lead in a : Poly {{\n score {{ | {notes} | }}\n {modifiers}\n}}\npart song in a : Mono {{\n score {{ | g4:h a4:h | }}\n lyrics \"one two\"\n}}\n{}\n",
                tracks.join("\n")
            );
            let ws = compile_source_str("siblings.mz", &src).unwrap();
            let plan = PerformancePlan::new(&ws, &ws.topology);
            let words = &plan.generic("song").unwrap().written().score.syllables;
            assert_eq!(words.len(), 2);
            assert_eq!(words[0].span.end, words[1].span.start);
            assert_ne!(words[0].text, words[1].text);
            let keys = plan.track("keys").unwrap();
            assert!(keys.written().score.syllables.is_empty());
            let ordinary = keys.performed().unwrap();
            let bowed = plan.track("arco").unwrap().performed().unwrap();
            for (a, b) in ordinary.tones.iter().zip(&bowed.tones) {
                assert_eq!(
                    (a.tone_id, a.voicing_id, a.velocity, a.tie_from),
                    (b.tone_id, b.voicing_id, b.velocity, b.tie_from)
                );
                assert!(
                    keys.written()
                        .performance
                        .tone_sources
                        .contains_key(&a.tone_id)
                );
            }
            if tied {
                assert_eq!(
                    ordinary
                        .tones
                        .iter()
                        .filter(|t| t.tie_from.is_some())
                        .count(),
                    2
                );
                assert_eq!(ordinary.allocations, bowed.allocations);
                assert!(bowed.allocations[2].1 && bowed.allocations[3].1);
            } else {
                assert!(ordinary.tones[0].velocity > ordinary.tones[3].velocity);
                assert!(ordinary.tones[0].release.0 > bowed.tones[0].release.0);
                assert_eq!(bowed.tones[0].release, bowed.tones[2].onset);
            }
            (ordinary.clone(), bowed.clone(), words.clone())
        };
        let mut reverse = TRACKS;
        reverse.reverse();
        assert_eq!(inspect(TRACKS), inspect(reverse));
    }
}

#[test]
fn compound_conflicts_name_both_choices_at_the_note_and_only_fail_the_bowed_layer() {
    for (first, second) in [
        ("down", "up"),
        ("stopped", "open"),
        ("pizz", "spiccato"),
        ("sul_g", "sul_d"),
    ] {
        let note = format!("g4:h@{first}@{second}");
        let src = format!(
            "{HEAD}part lead in a : Poly {{\n score {{ | {note} a4:h | }}\n}}\n{}\n",
            TRACKS.join("\n")
        );
        let ws = compile_source_str("clash.mz", &src).unwrap();
        let plan = PerformancePlan::new(&ws, &ws.topology);
        assert!(plan.track("keys").unwrap().performed().is_ok());
        let a = plan.track("arco").unwrap().performed().unwrap_err();
        let b = plan.track("doubled").unwrap().performed().unwrap_err();
        assert!(std::ptr::eq(a, b));
        let events = planned_events(&plan);
        assert_eq!(events.len(), 1);
        let d = &events[0].diagnostic;
        assert!(
            d.message.contains(first) && d.message.contains(second),
            "{d:?}"
        );
        assert_eq!(&src[d.span.start as usize..d.span.end as usize], &note[4..]);
    }
}

#[test]
fn named_strings_bind_separately_to_each_family() {
    let src = format!(
        "{HEAD}part lead in a : Poly {{\n score {{ | g4:w@sul_g@up | }}\n}}\n{}\ntrack viola = lead -> synth.string_instrument(family = 1) -> master\n",
        TRACKS[1]
    );
    let ws = compile_source_str("families.mz", &src).unwrap();
    let plan = PerformancePlan::new(&ws, &ws.topology);
    for (id, index) in [("arco", 0), ("viola", 1)] {
        let notes = &plan
            .track(id)
            .unwrap()
            .performed()
            .unwrap()
            .string_plan
            .as_ref()
            .unwrap()
            .notes;
        assert_eq!(notes[0].string_idx, index);
        assert_eq!(notes[0].bow_dir, muz_types::BowDirection::Up);
    }
    assert_eq!(plan.lowering_count(), 2);
}

#[test]
fn a_cached_body_points_to_the_moved_technique() {
    let src = format!(
        "{HEAD}part lead in a : Poly {{\n score {{ | g4:w@down@up | }}\n}}\n{}\n",
        TRACKS[1]
    );
    let mut session = muz_score::CompileSession::new();
    session.compile_source_str("clash.mz", &src).unwrap();
    let edited = format!("// moved line\n{src}");
    let warm = session.compile_source_str("clash.mz", &edited).unwrap();
    assert!(session.last_report().part_bodies_recomputed.is_empty());
    let cold = compile_source_str("clash.mz", &edited).unwrap();
    assert_eq!(warm.parts, cold.parts);
    let diag = muz_perform::performance_diagnostics(&warm).remove(0);
    assert_eq!(
        &edited[diag.span.start as usize..diag.span.end as usize],
        "@down@up"
    );
}
