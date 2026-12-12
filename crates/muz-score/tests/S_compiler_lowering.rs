#![allow(non_snake_case)]
//! The one lowering of `score`/`drums` notation: part blocks and pattern
//! values give the same music, degree notes have one reference frame, ids are
//! structural, drum lanes and note annotations are checked, and a tie that
//! leads nowhere lets the note ring.

use muz_score::{CompiledWorkspace, PitchSpec, ScoreEvent, compile_source_str};
use muz_types::{CANONICAL_PPQ, DefId, Diagnostic};

const BEAT: i64 = CANONICAL_PPQ;

fn compile(src: &str) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
    compile_source_str("probe.mz", src)
}

#[track_caller]
fn ok(src: &str) -> CompiledWorkspace {
    compile(src).unwrap_or_else(|d| panic!("expected success, got {d:#?}"))
}

#[track_caller]
fn expect_code(src: &str, code: &str) -> Diagnostic {
    let diags = match compile(src) {
        Ok(_) => panic!("expected {code} for:\n{src}"),
        Err(diags) => diags,
    };
    diags
        .iter()
        .find(|d| d.code == code)
        .unwrap_or_else(|| panic!("expected {code}, got {diags:#?}"))
        .clone()
}

/// (onset in beats, MIDI pitches) of every voicing of a part.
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

/// Which tones are tied or slurred from an earlier one, per voicing.
fn links(ws: &CompiledWorkspace, part: &str) -> Vec<Vec<bool>> {
    ws.parts[part]
        .score
        .events
        .iter()
        .map(|ScoreEvent::Voicing { tones, .. }| {
            tones.iter().map(|t| t.tie_from.is_some()).collect()
        })
        .collect()
}

fn tone_ids(ws: &CompiledWorkspace, part: &str) -> Vec<DefId> {
    ws.parts[part]
        .score
        .events
        .iter()
        .flat_map(
            |ScoreEvent::Voicing {
                 voicing_id, tones, ..
             }| { std::iter::once(*voicing_id).chain(tones.iter().map(|t| t.id)) },
        )
        .collect()
}

// ------------------------------------------------------- one lowering, one frame

const MIXED: &str = "| ^1:q ^2 b^3 ^4 | ^6:q #^5 e4~>f#4:h |";

#[test]
fn a_part_block_and_a_pattern_value_give_the_same_music() {
    let src = format!(
        "piece same\nmeter 4/4\nkey E minor\nform a:2\nharmony a = | G7 | G7 |\n\
         part blk : Poly {{ score {{ {MIXED} }} }}\n\
         let m = score {{ {MIXED} }}\n\
         part val : Poly = m\n\
         part spliced : Poly {{ score {{ #{{m}} }} }}\n"
    );
    let ws = ok(&src);
    let expected = vec![
        (0.0, vec![67]),
        (1.0, vec![69]),
        (2.0, vec![70]),
        (3.0, vec![72]),
        (4.0, vec![76]),
        (5.0, vec![75]),
        (6.0, vec![64]),
        (7.0, vec![66]),
    ];
    assert_eq!(notes(&ws, "blk"), expected);
    assert_eq!(notes(&ws, "val"), expected);
    assert_eq!(notes(&ws, "spliced"), expected);
    // The glide's second half is slurred from its first half in every form.
    for part in ["blk", "val", "spliced"] {
        assert_eq!(links(&ws, part)[7], vec![true], "{part}");
    }
}

#[test]
fn drum_blocks_and_drum_values_give_the_same_hits() {
    let src = "piece drums\nmeter 4/4\nform a:1\n\
               part dblk : Drums { drums { | kick: X . x . |\n | hat: x x o x | } }\n\
               let d = drums { | kick: X . x . |\n | hat: x x o x | }\n\
               part dval : Drums = d\n";
    let ws = ok(src);
    let expected = vec![
        (0.0, vec![36, 42]),
        (1.0, vec![42]),
        (2.0, vec![36, 46]),
        (3.0, vec![42]),
    ];
    assert_eq!(notes(&ws, "dblk"), expected);
    assert_eq!(notes(&ws, "dval"), expected);
    for part in ["dblk", "dval"] {
        let perf = &ws.parts[part].performance;
        let ScoreEvent::Voicing { tones, .. } = &ws.parts[part].score.events[0];
        assert_eq!(perf.tone_meta[&tones[0].id].tags, vec!["kick".to_owned()]);
        assert_eq!(perf.tone_meta[&tones[1].id].tags, vec!["hat".to_owned()]);
    }
}

#[test]
fn degrees_count_from_the_chord_root_through_chord_then_key() {
    let src = "piece frame\nmeter 4/4\nkey C major\nform a:1 b:1 c:1 d:1 e:1\n\
               harmony a = | G7 |\nharmony b = | Cm |\nharmony c = | C9 |\n\
               harmony d = | C |\nharmony e = | Cdim7 |\n\
               part g in a { score { | ^1:e ^2 ^3 ^4 ^5 ^6 ^7 ^8 | } }\n\
               part m in b { score { | ^1:q ^3 b^3 ^5 | } }\n\
               part n in c { score { | ^9:h ^2_5:h | } }\n\
               part t in d { score { | ^7:h ^0:h | } }\n\
               part o in e { score { | ^5:h ^7:h | } }\n";
    let ws = ok(src);
    let pitches =
        |part: &str| -> Vec<i32> { notes(&ws, part).into_iter().flat_map(|(_, p)| p).collect() };
    // Over G7 in C major: chord tones G B D F, other steps from the key.
    assert_eq!(pitches("g"), vec![67, 69, 71, 72, 74, 76, 77, 79]);
    // `^3` is the chord's own third; `b` lowers the result.
    assert_eq!(pitches("m"), vec![60, 63, 62, 67]);
    // The ninth of C9 above the root; `_5` puts the root in octave 5.
    assert_eq!(pitches("n"), vec![74, 74]);
    // `^7` over a triad is the key's seventh above the root, never the octave.
    assert_eq!(pitches("t"), vec![71, 59]);
    // The diminished fifth and seventh of a diminished seventh chord.
    assert_eq!(pitches("o"), vec![66, 69]);
}

#[test]
fn a_pattern_value_follows_the_harmony_of_each_place() {
    let src = "piece follow\nmeter 4/4\nform a:1 b:1\n\
               harmony a = | G |\nharmony b = | F |\n\
               let m = score { | ^1:h ^3:h | }\n\
               part x in a = m\npart x in b = m\n";
    let ws = ok(src);
    assert_eq!(
        notes(&ws, "x"),
        vec![
            (0.0, vec![67]),
            (2.0, vec![71]),
            (4.0, vec![65]),
            (6.0, vec![69])
        ]
    );
}

#[test]
fn a_degree_where_no_chord_is_active_is_an_error() {
    let src = "piece nochord\nmeter 4/4\nkey C major\nform a:1 b:1\nharmony a = | C |\n\
               part x { score { | ^1:w | ^3:w | } }\n";
    let d = expect_code(src, "E0383");
    assert!(
        d.message.contains("bar 1 of section `b#1`"),
        "{}",
        d.message
    );
    let src = "piece nochord\nmeter 4/4\nform a:1\nlet m = score { | ^1:w | }\npart x = m\n";
    expect_code(src, "E0383");
}

#[test]
fn a_tie_continues_only_the_pitches_it_is_written_on() {
    let src = "piece ties\nmeter 4/4\nform a:1\n\
               part x { score { | [c4~ e4~ g4]:h [c4 e4 g4]:h | } }\n\
               let m = score { | [c4~ e4~ g4]:h [c4 e4 g4]:h | }\n\
               part y = m\n";
    let ws = ok(src);
    for part in ["x", "y"] {
        assert_eq!(
            links(&ws, part),
            vec![vec![false, false, false], vec![true, true, false]],
            "{part}"
        );
    }
}

// ------------------------------------------------------------- structural ids

const HUMANIZED: &str = "part keys : Poly {\n  score { | c4:q d4 e4 f4 | }\n  \
                         with humanize(time = 20ms, vel = 10%)\n}\n";

#[test]
fn editing_one_part_keeps_the_ids_of_another() {
    let head = "piece ids\nmeter 4/4\ntempo 120bpm\nform a:1\n";
    let before = ok(&format!(
        "{head}part bass : Mono {{ score {{ | c2:h c2:h | }} }}\n{HUMANIZED}"
    ));
    let after = ok(&format!(
        "{head}part bass : Mono {{ score {{ | c2:h c2:q c2:q | }} }}\n{HUMANIZED}"
    ));
    let alone = ok(&format!("{head}{HUMANIZED}"));
    assert_eq!(tone_ids(&before, "keys"), tone_ids(&after, "keys"));
    assert_eq!(tone_ids(&before, "keys"), tone_ids(&alone, "keys"));
    // Humanize metadata keyed by those ids is unchanged as well.
    assert_eq!(
        before.parts["keys"].performance.tone_meta,
        after.parts["keys"].performance.tone_meta
    );
}

#[test]
fn inserting_a_note_keeps_the_ids_of_notes_at_other_onsets() {
    let head = "piece ids\nmeter 4/4\nform a:1\n";
    let before = ok(&format!(
        "{head}part p {{ score {{ | c4:q d4 e4 f4 | }} }}\n"
    ));
    let after = ok(&format!(
        "{head}part p {{ score {{ | c4:e c#4:e d4:q e4 f4 | }} }}\n"
    ));
    let ids = |ws: &CompiledWorkspace| -> Vec<(i64, Vec<DefId>)> {
        ws.parts["p"]
            .score
            .events
            .iter()
            .map(|ScoreEvent::Voicing { at, tones, .. }| {
                (at.0, tones.iter().map(|t| t.id).collect())
            })
            .collect()
    };
    let (b, a) = (ids(&before), ids(&after));
    for (at, tones) in &b {
        let same = a.iter().find(|(t, _)| t == at).map(|(_, ids)| ids);
        assert_eq!(same, Some(tones), "notes at tick {at}");
    }
    // Every id of a part is distinct.
    let all = tone_ids(&after, "p");
    let unique: std::collections::BTreeSet<_> = all.iter().collect();
    assert_eq!(unique.len(), all.len());
}

#[test]
fn the_same_pattern_in_two_sections_gets_distinct_ids() {
    let src = "piece twice\nmeter 4/4\nform a:1 b:1 a:1\n\
               let m = score { | c4:w | }\npart x in a = m\n";
    let ws = ok(src);
    let ids = tone_ids(&ws, "x");
    assert_eq!(ids.len(), 4);
    assert_ne!(ids[0], ids[2]);
    assert_ne!(ids[1], ids[3]);
}

// ---------------------------------------------------------------- drum lanes

#[test]
fn an_unknown_drum_lane_is_an_error_in_both_forms() {
    let block = "piece lanes\nmeter 4/4\nform a:1\n\
                 part d : Drums { drums { | kik: x . x . | } }\n";
    let d = expect_code(block, "E0379");
    assert!(d.message.contains("`kick`"), "{}", d.message);
    let value = "piece lanes\nmeter 4/4\nform a:1\n\
                 let d = drums { | tom9: x . x . | }\npart p : Drums = d\n";
    let diags = compile(value).expect_err("unknown lane in a value");
    assert!(
        diags
            .iter()
            .any(|d| d.message.contains("unknown drum lane `tom9`")),
        "{diags:#?}"
    );
}

#[test]
fn a_drum_lane_that_does_not_divide_the_bar_warns() {
    let src = "piece steps\nmeter 4/4\nform a:1\n\
               part d : Drums { drums { | kick: x . x . x . x . x . x . |\n | hat: x x x x x | } }\n";
    let ws = ok(src);
    let uneven: Vec<_> = ws.warnings.iter().filter(|w| w.code == "W0314").collect();
    assert_eq!(uneven.len(), 1, "{:#?}", ws.warnings);
    assert!(uneven[0].message.contains("`hat`"), "{}", uneven[0].message);
    // Twelve steps in 4/4 are triplets of every beat, not a mistake.
    assert!(!uneven[0].message.contains("`kick`"));
}

// ------------------------------------------------------------ note annotations

#[test]
fn an_unknown_annotation_is_an_error() {
    let src = "piece ann\nmeter 4/4\nform a:1\npart p { score { | c4:w@stacato | } }\n";
    let d = expect_code(src, "E0377");
    assert!(d.message.contains("`staccato`"), "{}", d.message);
    let src = "piece ann\nmeter 4/4\nform a:1\nlet m = score { | c4:w@sfz | }\npart p = m\n";
    let diags = compile(src).expect_err("unknown annotation in a value");
    assert!(
        diags.iter().any(|d| d.message.contains("`@sfz`")),
        "{diags:#?}"
    );
}

#[test]
fn velocity_outside_its_range_is_an_error() {
    let src = "piece vel\nmeter 4/4\nform a:1\npart p { score { | c4:w@vel(30) | } }\n";
    expect_code(src, "E0378");
    let ws = ok("piece vel\nmeter 4/4\nform a:1\npart p { score { | c4:w@vel(30%) | } }\n");
    let ScoreEvent::Voicing { tones, .. } = &ws.parts["p"].score.events[0];
    assert!((tones[0].velocity - 0.3).abs() < 1e-6);
}

#[test]
fn every_articulation_on_a_note_is_kept() {
    let src = "piece arts\nmeter 4/4\nform a:1\npart p { score { | c4:w@accent@tenuto | } }\n";
    let ws = ok(src);
    let ScoreEvent::Voicing { tones, .. } = &ws.parts["p"].score.events[0];
    let meta = &ws.parts["p"].performance.tone_meta[&tones[0].id];
    assert_eq!(meta.articulation.as_deref(), Some("accent+tenuto"));
    // Both effects apply: accent raises the velocity, tenuto barely shortens.
    assert!((tones[0].velocity - 0.8 * 1.15 * 1.02).abs() < 1e-5);
}

// ------------------------------------------------------------------ let ring

fn voicing(ws: &CompiledWorkspace, part: &str, beat: i64) -> (i64, f32, Vec<bool>) {
    ws.parts[part]
        .score
        .events
        .iter()
        .find_map(
            |ScoreEvent::Voicing {
                 at,
                 dur,
                 gate,
                 tones,
                 ..
             }| {
                (at.0 == beat * BEAT).then(|| {
                    (
                        dur.0,
                        *gate,
                        tones.iter().map(|t| t.tie_from.is_some()).collect(),
                    )
                })
            },
        )
        .unwrap_or_else(|| panic!("no voicing at beat {beat}"))
}

#[test]
fn a_last_note_tied_to_nothing_rings_through_the_tail() {
    let src = "piece ring\nmeter 4/4\ntempo 120bpm\ntail 2s\nform a:1\n\
               part p in a { score { | c4:h r:q e4~:q | } }\n\
               check p.span == 4beats\n";
    let ws = ok(src);
    // Two seconds of tail at 120 bpm are four beats past the last bar.
    let (dur, gate, _) = voicing(&ws, "p", 3);
    assert_eq!(dur, 5 * BEAT);
    assert_eq!(gate, 1.0);
    // The pattern span is unchanged, so span checks still hold.
    assert!(
        ws.check_assertions.iter().all(|c| c.passed),
        "{:?}",
        ws.check_assertions
    );
    // Notes without a dangling tie keep their written length.
    assert_eq!(voicing(&ws, "p", 0).0, 2 * BEAT);
}

#[test]
fn a_dangling_tie_rings_until_the_next_note_or_ties_across_sections() {
    let src = "piece ring\nmeter 4/4\nform a:1 b:1 c:1\n\
               part p in a { score { | c4:h e4~:h | } }\n\
               part p in b { score { | r:h g4~:h | } }\n\
               part p in c { score { | g4:w | } }\n";
    let ws = ok(src);
    // e4 rings over the rest until g4 starts.
    assert_eq!(voicing(&ws, "p", 2).0, 4 * BEAT);
    // g4 continues into the next section's g4 instead of re-attacking.
    assert_eq!(voicing(&ws, "p", 6).0, 2 * BEAT);
    assert_eq!(voicing(&ws, "p", 8).2, vec![true]);
}
