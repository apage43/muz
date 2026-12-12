#![allow(non_snake_case)]
//! Score lowering of the notation for barlines inside drum lanes, per-step
//! drum level and flam, grace notes, repeat endings, hairpins and fermatas.

use muz_score::{CompiledWorkspace, PitchSpec, ScoreEvent, compile_source_str};
use muz_types::{CANONICAL_PPQ, ScoreTick};

const BEAT: f64 = CANONICAL_PPQ as f64;

#[track_caller]
fn ok(src: &str) -> CompiledWorkspace {
    compile_source_str("probe.mz", src).unwrap_or_else(|d| panic!("expected success, got {d:#?}"))
}

#[track_caller]
fn err_codes(src: &str) -> Vec<String> {
    match compile_source_str("probe.mz", src) {
        Ok(_) => panic!("expected an error"),
        Err(d) => d.into_iter().map(|d| d.code.to_string()).collect(),
    }
}

/// (onset in beats, length in beats, MIDI pitch, velocity) of every tone of a part.
fn tones(ws: &CompiledWorkspace, part: &str) -> Vec<(f64, f64, f64, f32)> {
    let mut out = Vec::new();
    for ScoreEvent::Voicing { at, dur, tones, .. } in &ws.parts[part].score.events {
        for t in tones {
            let PitchSpec::Midi(m) = t.pitch else {
                panic!("unresolved pitch")
            };
            out.push((at.0 as f64 / BEAT, dur.0 as f64 / BEAT, m, t.velocity));
        }
    }
    out.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.2.total_cmp(&b.2)));
    out
}

fn onsets(ws: &CompiledWorkspace, part: &str) -> Vec<f64> {
    tones(ws, part).into_iter().map(|t| t.0).collect()
}

fn tags_of(ws: &CompiledWorkspace, part: &str) -> Vec<(f64, Vec<String>)> {
    let meta = &ws.parts[part].performance.tone_meta;
    let mut out = Vec::new();
    for ScoreEvent::Voicing { at, tones, .. } in &ws.parts[part].score.events {
        for t in tones {
            let tags = meta.get(&t.id).map(|m| m.tags.clone()).unwrap_or_default();
            out.push((at.0 as f64 / BEAT, tags));
        }
    }
    out.sort_by(|a, b| a.0.total_cmp(&b.0));
    out
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-6
}

const HEAD: &str = "piece n\nmeter 4/4\ntempo 120bpm\n";

// ---------------------------------------------------------------------------
// Drum lanes
// ---------------------------------------------------------------------------

#[test]
fn barlines_in_a_drum_lane_give_a_bar_each() {
    let src = format!(
        "{HEAD}form a:4\npart d : Drums {{ drums {{\n\
         | kick: x . . . | x x x x |\n\
         | snare: . . x . | . . . x | * 2\n}} }}\n"
    );
    let ws = ok(&src);
    assert!(ws.warnings.is_empty(), "{:#?}", ws.warnings);
    let kick: Vec<f64> = tones(&ws, "d")
        .into_iter()
        .filter(|t| t.2 == 36.0)
        .map(|t| t.0)
        .collect();
    assert_eq!(kick, [0.0, 4.0, 5.0, 6.0, 7.0, 8.0, 12.0, 13.0, 14.0, 15.0]);
    let snare: Vec<f64> = tones(&ws, "d")
        .into_iter()
        .filter(|t| t.2 == 38.0)
        .map(|t| t.0)
        .collect();
    assert_eq!(snare, [2.0, 7.0, 10.0, 15.0]);
}

#[test]
fn each_bar_of_a_lane_divides_its_own_bar() {
    // Eighths in bar one, triplet quarters in bar two.
    let src = format!(
        "{HEAD}form a:2\npart d : Drums {{ drums {{ | hat: x x x x x x x x | x x x x x x | }} }}\n"
    );
    let ws = ok(&src);
    let got = onsets(&ws, "d");
    assert_eq!(got.len(), 14);
    assert!(
        close(got[8], 4.0) && close(got[9], 4.0 + 2.0 / 3.0),
        "{got:?}"
    );
}

#[test]
fn a_drum_value_with_barlines_is_laid_out_in_the_meter_of_its_place() {
    let src = "piece n\nmeter 4/4, b: 3/4\ntempo 120bpm\nform a:1 b:2\n\
               let g = drums { | kick: x . x | x x x | }\npart d in b = g\n";
    let ws = ok(src);
    assert!(ws.warnings.is_empty(), "{:#?}", ws.warnings);
    assert_eq!(onsets(&ws, "d"), [4.0, 6.0, 7.0, 8.0, 9.0]);
}

#[test]
fn drum_steps_carry_their_own_level() {
    let src = format!(
        "{HEAD}form a:1\nlet soft = 30%\n\
         part d : Drums {{ drums {{ | snare: x@pp . X@vel(70%) g@ff x@vel(soft) . . . | }} }}\n"
    );
    let ws = ok(&src);
    let levels: Vec<f32> = tones(&ws, "d").into_iter().map(|t| t.3).collect();
    let pp = levels[0];
    assert!(pp < 0.4, "{levels:?}");
    assert!((levels[1] - 0.7).abs() < 1e-6, "{levels:?}");
    assert!(levels[2] > 0.8, "{levels:?}");
    assert!((levels[3] - 0.3).abs() < 1e-6, "{levels:?}");
}

#[test]
fn a_drum_value_in_a_function_reads_its_parameters_in_step_levels() {
    let src = format!(
        "{HEAD}form a:1\nfn hits(level) = drums {{ | snare: x@vel(level) . x . | }}\n\
         part d : Drums = hits(25%)\n"
    );
    let ws = ok(&src);
    let levels: Vec<f32> = tones(&ws, "d").into_iter().map(|t| t.3).collect();
    assert!((levels[0] - 0.25).abs() < 1e-6, "{levels:?}");
    assert!((levels[1] - 0.8).abs() < 1e-6, "{levels:?}");
}

#[test]
fn a_flam_adds_a_softer_grace_stroke_just_before_its_hit() {
    let src = format!("{HEAD}form a:1\npart d : Drums {{ drums {{ | snare: . . x@flam . | }} }}\n");
    let ws = ok(&src);
    let t = tones(&ws, "d");
    assert_eq!(t.len(), 2, "{t:?}");
    // The hit stays on beat 3; the grace is 0.04 beats earlier at half its level.
    assert!(close(t[1].0, 2.0), "{t:?}");
    assert!(close(t[0].0, 2.0 - 0.04), "{t:?}");
    assert!(close(t[0].1, 0.04), "{t:?}");
    assert!((t[0].3 - t[1].3 * 0.5).abs() < 1e-6, "{t:?}");
    assert_eq!(t[0].2, t[1].2);
    let tags = tags_of(&ws, "d");
    assert!(tags[0].1.iter().any(|t| t == "grace"), "{tags:?}");
    assert!(!tags[1].1.iter().any(|t| t == "grace"), "{tags:?}");
}

#[test]
fn a_flam_on_the_first_step_moves_its_hit_instead_of_starting_early() {
    let src = format!("{HEAD}form a:1\npart d : Drums {{ drums {{ | snare: x@flam . . . | }} }}\n");
    let ws = ok(&src);
    let t = tones(&ws, "d");
    assert!(close(t[0].0, 0.0) && close(t[1].0, 0.04), "{t:?}");
}

#[test]
fn unsupported_drum_step_annotations_are_errors() {
    let codes = err_codes(&format!(
        "{HEAD}form a:1\npart d : Drums {{ drums {{ | snare: x@stacato . . . | }} }}\n"
    ));
    assert_eq!(codes, ["E0377"]);
    let codes = err_codes(&format!(
        "{HEAD}form a:1\npart d : Drums {{ drums {{ | snare: x@vel(2) . . . | }} }}\n"
    ));
    assert_eq!(codes, ["E0378"]);
    let codes = err_codes(&format!(
        "{HEAD}form a:1\npart d : Drums {{ drums {{ | snare: x@flam(3) . . . | }} }}\n"
    ));
    assert_eq!(codes, ["E0376"]);
}

// ---------------------------------------------------------------------------
// Grace notes
// ---------------------------------------------------------------------------

#[test]
fn a_grace_note_sounds_on_the_beat_and_delays_its_note() {
    let src = format!("{HEAD}form a:1\npart p {{ score {{ | c4:g d4:q e4:h. | }} }}\n");
    let ws = ok(&src);
    assert!(ws.warnings.is_empty(), "{:#?}", ws.warnings);
    let t = tones(&ws, "p");
    assert_eq!(t.len(), 3);
    assert_eq!((t[0].2, t[1].2, t[2].2), (60.0, 62.0, 64.0));
    assert!(close(t[0].0, 0.0) && close(t[0].1, 0.125), "{t:?}");
    assert!(close(t[1].0, 0.125) && close(t[1].1, 0.875), "{t:?}");
    assert!(close(t[2].0, 1.0) && close(t[2].1, 3.0), "{t:?}");
    let tags = tags_of(&ws, "p");
    assert!(tags[0].1.iter().any(|t| t == "grace"), "{tags:?}");
}

#[test]
fn several_grace_notes_take_at_most_half_of_a_short_note() {
    let src = format!(
        "{HEAD}form a:1\npart p {{ score {{ | c4:g d4:g e4:s r:s r:h. | [c4 e4]:g [d4 f4]:w | }} }}\n"
    );
    let ws = ok(&src.replace("form a:1", "form a:2"));
    let t = tones(&ws, "p");
    // Two graces into a sixteenth share half of it.
    assert!(close(t[0].0, 0.0) && close(t[0].1, 0.0625), "{t:?}");
    assert!(close(t[1].0, 0.0625), "{t:?}");
    assert!(close(t[2].0, 0.125) && close(t[2].1, 0.125), "{t:?}");
    // A grace chord before a chord.
    let bar2: Vec<_> = t.iter().filter(|x| x.0 >= 4.0).collect();
    assert_eq!(bar2.len(), 4);
    assert!(close(bar2[0].0, 4.0) && close(bar2[1].0, 4.0), "{bar2:?}");
    assert!(
        close(bar2[2].0, 4.125) && close(bar2[2].1, 3.875),
        "{bar2:?}"
    );
}

#[test]
fn a_grace_note_in_a_pattern_value_is_a_tagged_note() {
    let src = format!(
        "{HEAD}form a:1\nlet m = score {{ | c4:g d4:w | }}\npart p = m\n\
         check len(notes(m)) == 2\ncheck notes(m)[0].dur == 0.125beats\n\
         check \"grace\" == notes(m)[0].tags[0]\ncheck span(m) == 4beats\n"
    );
    let ws = ok(&src);
    for c in &ws.check_assertions {
        assert!(c.passed, "line {}: {:?}", c.line, c.comparison);
    }
}

#[test]
fn a_grace_with_nothing_to_lead_into_is_an_error() {
    assert_eq!(
        err_codes(&format!(
            "{HEAD}form a:1\npart p {{ score {{ | c4:w d4:g | }} }}\n"
        )),
        ["E0145"]
    );
}

// ---------------------------------------------------------------------------
// Repeat endings
// ---------------------------------------------------------------------------

#[test]
fn first_and_second_endings_play_on_their_passes() {
    let src =
        format!("{HEAD}form a:5\npart p {{ score {{ | c4:w |1 d4:w |2 e4:w | * 2 | f4:w | }} }}\n");
    let ws = ok(&src);
    assert!(ws.warnings.is_empty(), "{:#?}", ws.warnings);
    let pitches: Vec<f64> = tones(&ws, "p").into_iter().map(|t| t.2).collect();
    assert_eq!(pitches, [60.0, 62.0, 60.0, 64.0, 65.0]);
    assert_eq!(onsets(&ws, "p"), [0.0, 4.0, 8.0, 12.0, 16.0]);
}

#[test]
fn an_ending_lasts_until_the_next_ending_and_may_name_several_passes() {
    let src = format!(
        "{HEAD}form a:8\nlet m = score {{ | c4:w |1,2 d4:w | e4:w |3 g4:w | * 3 }}\npart p = m\n\
         check span(m) == 32beats\n"
    );
    let ws = ok(&src);
    let pitches: Vec<f64> = tones(&ws, "p").into_iter().map(|t| t.2).collect();
    assert_eq!(pitches, [60.0, 62.0, 64.0, 60.0, 62.0, 64.0, 60.0, 67.0]);
    assert!(ws.check_assertions.iter().all(|c| c.passed));
}

#[test]
fn a_form_less_piece_counts_only_the_bars_that_play() {
    let src = format!("{HEAD}part p {{ score {{ | c4:w |1 d4:w |2 e4:w | * 2 }} }}\n");
    let ws = ok(&src);
    let end = ws.topology.spine.sections.last().unwrap().span.end;
    assert_eq!(end, ScoreTick(4 * 4 * CANONICAL_PPQ));
    // A drum lane with barlines counts each of its bars.
    let src = format!("{HEAD}part d : Drums {{ drums {{ | kick: x . . . | x x x x | * 3 }} }}\n");
    let ws = ok(&src);
    let end = ws.topology.spine.sections.last().unwrap().span.end;
    assert_eq!(end, ScoreTick(6 * 4 * CANONICAL_PPQ));
}

// ---------------------------------------------------------------------------
// Hairpins
// ---------------------------------------------------------------------------

#[test]
fn a_crescendo_moves_the_level_to_the_next_dynamic() {
    let src = format!(
        "{HEAD}form a:2\npart p {{ score {{ | c4:q@p@< d4:q e4:q f4:q@f | g4:q@> a4:q b4:q c5:q@p | }} }}\n"
    );
    let ws = ok(&src);
    let v: Vec<f32> = tones(&ws, "p").into_iter().map(|t| t.3).collect();
    let (p, f) = (v[0], v[3]);
    assert!(p < f, "{v:?}");
    for (i, got) in v[..4].iter().enumerate() {
        let want = p + (f - p) * i as f32 / 3.0;
        assert!((got - want).abs() < 1e-5, "{i}: {v:?}");
    }
    // The decrescendo runs back down; the level stays after it.
    assert!(
        (v[4] - f).abs() < 1e-6 && v[5] < v[4] && v[6] < v[5],
        "{v:?}"
    );
    assert!((v[7] - p).abs() < 1e-6, "{v:?}");
}

#[test]
fn a_hairpin_keeps_the_accents_of_spliced_notes() {
    let src = format!(
        "{HEAD}form a:1\nlet accents = seq([note(60, 1beats, velocity = 0.4), note(62, 1beats, velocity = 0.8)])\n\
         part p {{ score {{ | e4:q@vel(40%)@< #{{accents}} f4:q@vel(80%) | }} }}\n"
    );
    let ws = ok(&src);
    let v: Vec<f32> = tones(&ws, "p").into_iter().map(|t| t.3).collect();
    // The line runs 0.4 -> 0.8 over three beats; the spliced notes keep their 1:2 ratio.
    let line = |beat: f32| 0.4 + 0.4 * beat / 3.0;
    assert!((v[1] - 0.4 * line(1.0) / 0.4).abs() < 1e-5, "{v:?}");
    assert!(
        (v[2] - (0.8 * line(2.0) / 0.4).min(1.0)).abs() < 1e-5,
        "{v:?}"
    );
    assert!((v[3] - 0.8).abs() < 1e-6, "{v:?}");
}

// ---------------------------------------------------------------------------
// Fermatas
// ---------------------------------------------------------------------------

#[test]
fn a_fermata_holds_the_whole_piece_on_its_note() {
    let src = format!(
        "{HEAD}form a:2\npart p {{ score {{ | c4:h d4:h@fermata | e4:w | }} }}\n\
         part q {{ score {{ | g3:w | c3:w | }} }}\n"
    );
    let ws = ok(&src);
    let spine = &ws.topology.spine;
    let secs = |beats: f64| spine.ticks_to_seconds(ScoreTick((beats * BEAT) as i64)).0;
    // At 120 bpm: c4 at 0 s, d4 at 1 s held for 2 s, e4 at 3 s, end at 5 s.
    assert!(close(secs(2.0), 1.0), "{}", secs(2.0));
    assert!(close(secs(4.0), 3.0), "{}", secs(4.0));
    assert!(close(secs(8.0), 5.0), "{}", secs(8.0));
    // The note's own record shows the mark.
    let meta = &ws.parts["p"].performance.tone_meta;
    assert!(
        meta.values()
            .any(|m| m.articulation.as_deref() == Some("fermata"))
    );
    // The tail after the form keeps the written tempo.
    let tail = spine.tail_end_tick();
    assert_eq!(tail.0 - 8 * CANONICAL_PPQ, (4.5 * 2.0 * BEAT) as i64);
}

#[test]
fn a_fermata_takes_a_hold_factor_and_overlapping_holds_take_the_largest() {
    let src = format!(
        "{HEAD}form a:1\npart p {{ score {{ | c4:h@fermata(3) d4:h | }} }}\n\
         part q {{ score {{ | e4:q@fermata g4:q r:h | }} }}\n"
    );
    let ws = ok(&src);
    let spine = &ws.topology.spine;
    let secs = |beats: f64| spine.ticks_to_seconds(ScoreTick((beats * BEAT) as i64)).0;
    // Beats 0-2 run three times slower (the larger factor wins over beat 0-1).
    assert!(close(secs(1.0), 1.5), "{}", secs(1.0));
    assert!(close(secs(2.0), 3.0), "{}", secs(2.0));
    assert!(close(secs(4.0), 4.0), "{}", secs(4.0));
}

#[test]
fn a_fermata_in_a_tempo_ramp_slows_the_ramp_where_it_falls() {
    let plain = ok(
        "piece n\nmeter 4/4\ntempo ramp(60bpm -> 120bpm)\nform a:1\npart p { score { | c4:h d4:h | } }\n",
    );
    let held = ok(
        "piece n\nmeter 4/4\ntempo ramp(60bpm -> 120bpm)\nform a:1\npart p { score { | c4:h d4:h@fermata | } }\n",
    );
    let at = |ws: &CompiledWorkspace, beats: f64| {
        ws.topology
            .spine
            .ticks_to_seconds(ScoreTick((beats * BEAT) as i64))
            .0
    };
    // Up to the fermata nothing changes; the held half bar takes twice as long.
    assert!((at(&plain, 2.0) - at(&held, 2.0)).abs() < 1e-6);
    let plain_hold = at(&plain, 4.0) - at(&plain, 2.0);
    let held_hold = at(&held, 4.0) - at(&held, 2.0);
    assert!(
        (held_hold - 2.0 * plain_hold).abs() < 1e-3,
        "{plain_hold} {held_hold}"
    );
}

#[test]
fn a_fermata_factor_must_be_a_number_of_at_least_one() {
    assert_eq!(
        err_codes(&format!(
            "{HEAD}form a:1\npart p {{ score {{ | c4:w@fermata(0.5) | }} }}\n"
        )),
        ["E0376"]
    );
}

#[test]
fn a_grace_note_sings_the_syllable_of_the_note_it_leads_into() {
    let src = "piece p\nform a:1\npart vox : Vocal(voice = \"alto\", mode = Melody) {\n\
               score { | c5:h b4:g c5:h | }\n lyrics \"one two\" }\n";
    let ws = ok(src);
    assert!(
        ws.warnings.iter().all(|w| w.code != "W0302"),
        "{:#?}",
        ws.warnings
    );
    let sung: Vec<(f64, f64, &str)> = ws.parts["vox"]
        .score
        .syllables
        .iter()
        .map(|s| {
            (
                s.span.start.0 as f64 / BEAT,
                s.span.end.0 as f64 / BEAT,
                s.text.as_str(),
            )
        })
        .collect();
    // "two" starts with the grace on beat 3 and lasts to the end of its note.
    assert_eq!(sung, [(0.0, 2.0, "one"), (2.0, 4.0, "two")]);
}
