#![allow(non_snake_case)]
//! Notation added to `score` and `drums` blocks: barlines inside a drum lane,
//! per-step drum annotations (`x@pp`, `x@flam`), grace notes (`c4:g`), repeat
//! endings (`|1`, `|2`), hairpins (`@<`, `@>`) and fermatas (`@fermata`).

use muz_syntax::{
    DrumStepKind, DrumsBlock, ExprKind, HairpinKind, Item, NoteAnnotation, ParseOutput, ScoreBlock,
    ScoreItem, format_source, parse,
};

fn p(src: &str) -> ParseOutput {
    let out = parse("t.mz", src);
    assert_eq!(out.cst.text(), src);
    out
}

fn codes(out: &ParseOutput) -> Vec<&str> {
    out.diagnostics.iter().map(|d| d.code.as_str()).collect()
}

fn let_value(out: &ParseOutput) -> &ExprKind {
    out.file
        .items
        .iter()
        .find_map(|i| match i {
            Item::Let(l) => Some(&l.value.kind),
            _ => None,
        })
        .expect("a let")
}

fn score(out: &ParseOutput) -> &ScoreBlock {
    match let_value(out) {
        ExprKind::Score(s) => s,
        other => panic!("not a score: {other:?}"),
    }
}

fn drums(out: &ParseOutput) -> &DrumsBlock {
    match let_value(out) {
        ExprKind::Drums(d) => d,
        other => panic!("not drums: {other:?}"),
    }
}

/// Formats `src`, checks the result parses cleanly, formats to itself, and
/// returns it.
fn fmt(src: &str) -> String {
    let formatted = format_source("t.mz", src).expect("formats");
    let again = p(&formatted);
    assert!(again.diagnostics.is_empty(), "{:?}", again.diagnostics);
    assert_eq!(
        format_source("t.mz", &formatted).expect("formats"),
        formatted
    );
    formatted
}

#[test]
fn a_drum_lane_carries_barlines() {
    let src = "let d = drums {\n  | kick: x . . . | x x x x |\n  | snare: . . x . | . . . x |\n}\n";
    let out = p(src);
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    let g = &drums(&out).groups;
    assert_eq!(g.len(), 1);
    assert_eq!(g[0].bar_count(), 2);
    let kick = &g[0].lanes[0];
    assert_eq!(kick.barlines, vec![4]);
    let bars = kick.bars();
    assert_eq!(bars.len(), 2);
    assert!(bars[1].iter().all(|(k, _)| *k == DrumStepKind::Hit));
    assert_eq!(fmt(src), src);
}

#[test]
fn a_pipe_before_another_lane_or_the_line_end_still_ends_the_row() {
    let out = p("let d = drums { | kick: x . . . | open_hat: . o . o | snare: . . x . | * 2 }\n");
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    let g = &drums(&out).groups[0];
    let names: Vec<_> = g.lanes.iter().map(|l| l.name.name.as_str()).collect();
    assert_eq!(names, ["kick", "open_hat", "snare"]);
    assert!(g.lanes.iter().all(|l| l.barlines.is_empty()));
    assert_eq!(g.repeat, 2);
}

#[test]
fn lanes_of_one_group_must_have_the_same_bars() {
    let out = p("let d = drums {\n  | kick: x . . . | x x x x |\n  | snare: . . x . |\n}\n");
    assert_eq!(codes(&out), ["E0148"], "{:?}", out.diagnostics);
    let span = out.diagnostics[0].span;
    assert!(out.cst.text()[span.start as usize..span.end as usize].starts_with("snare"));
}

#[test]
fn drum_steps_take_glued_annotations() {
    let src = "let d = drums { | snare: x@pp . X@vel(70%) x@flam | }\n";
    let out = p(src);
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    let lane = &drums(&out).groups[0].lanes[0];
    assert_eq!(lane.steps.len(), 4);
    assert!(matches!(
        lane.annotations_of(0),
        [NoteAnnotation::Dynamic { name, .. }] if name == "pp"
    ));
    assert!(lane.annotations_of(1).is_empty());
    assert!(matches!(
        lane.annotations_of(2),
        [NoteAnnotation::Velocity { .. }]
    ));
    assert!(matches!(
        lane.annotations_of(3),
        [NoteAnnotation::Articulation { name, .. }] if name == "flam"
    ));
    assert_eq!(fmt(src), src);
}

#[test]
fn a_grace_note_is_marked_and_takes_no_duration() {
    let src = "let m = score { | c4:g [d4 f4]:g e4:h g4:h | }\n";
    let out = p(src);
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    let items = &score(&out).segments[0].bars[0].items;
    assert!(matches!(
        items[0],
        ScoreItem::Note {
            grace: true,
            duration: None,
            ..
        }
    ));
    assert!(matches!(items[1], ScoreItem::Chord { grace: true, .. }));
    assert!(matches!(items[2], ScoreItem::Note { grace: false, .. }));
    assert_eq!(fmt(src), src);
}

#[test]
fn a_grace_note_needs_a_note_after_it_in_its_segment() {
    for src in [
        "let m = score { | c4:w d4:g | }\n",
        "let m = score { | d4:g r:w | }\n",
        "let m = score { | d4:g #{x} | }\n",
        "let m = score { | c4:h d4:g | * 2 | e4:w | }\n",
    ] {
        let out = p(src);
        assert_eq!(codes(&out), ["E0145"], "{src}: {:?}", out.diagnostics);
        let span = out.diagnostics[0].span;
        assert_eq!(
            &src[span.start as usize..span.end as usize],
            "d4:g",
            "{src}"
        );
    }
    // Across a barline is fine.
    let out = p("let m = score { | c4:h. d4:g e4:q | d4:g c4:w | }\n");
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
}

#[test]
fn repeat_endings_are_glued_to_their_barline() {
    let src = "let m = score { | c4:w |1 d4:w |2 e4:w | * 2 }\n";
    let out = p(src);
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    let bars = &score(&out).segments[0].bars;
    assert_eq!(bars.len(), 3);
    assert_eq!(bars[0].ending, None);
    assert_eq!(bars[1].ending.as_ref().unwrap().passes, vec![1]);
    assert_eq!(bars[2].ending.as_ref().unwrap().passes, vec![2]);
    assert_eq!(fmt(src), src);
    let out = p("let m = score { | c4:w |1,3 d4:w |2 e4:w | * 3 }\n");
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    assert_eq!(
        score(&out).segments[0].bars[1]
            .ending
            .as_ref()
            .unwrap()
            .passes,
        vec![1, 3]
    );
}

#[test]
fn an_ending_must_name_a_pass_that_plays() {
    let src = "let m = score { | c4:w |1 d4:w |3 e4:w | * 2 }\n";
    let out = p(src);
    assert_eq!(codes(&out), ["E0146"], "{:?}", out.diagnostics);
    let span = out.diagnostics[0].span;
    assert_eq!(&src[span.start as usize..span.end as usize], "3");
    let out = p("let m = score { | c4:w |0 d4:w | * 2 }\n");
    assert_eq!(codes(&out), ["E0138"], "{:?}", out.diagnostics);
    // A digit after a spaced barline is still not notation.
    let out = p("let m = score { | c4:w | 1 d4:w | }\n");
    assert_eq!(codes(&out), ["E0110"], "{:?}", out.diagnostics);
}

#[test]
fn hairpins_are_annotations_glued_to_a_note() {
    let src = "let m = score { | c4:q@p@< d4:q e4:q f4:q@f | g4:q@> a4:q b4:q c5:q@pp | }\n";
    let out = p(src);
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    let bars = &score(&out).segments[0].bars;
    let ScoreItem::Note { annotations, .. } = &bars[0].items[0] else {
        panic!()
    };
    assert!(matches!(
        annotations[1],
        NoteAnnotation::Hairpin {
            kind: HairpinKind::Crescendo,
            ..
        }
    ));
    let ScoreItem::Note { annotations, .. } = &bars[1].items[0] else {
        panic!()
    };
    assert!(matches!(
        annotations[0],
        NoteAnnotation::Hairpin {
            kind: HairpinKind::Decrescendo,
            ..
        }
    ));
    assert_eq!(fmt(src), src);
}

#[test]
fn a_hairpin_needs_a_dynamic_to_end_on() {
    let src = "let m = score { | c4:q@p@< d4:q e4:q f4:q | }\n";
    let out = p(src);
    assert_eq!(codes(&out), ["E0147"], "{:?}", out.diagnostics);
    let span = out.diagnostics[0].span;
    assert_eq!(&src[span.start as usize..span.end as usize], "@<");
    // A grace note's own level does not end it, and a grace cannot start one.
    let out = p("let m = score { | c4:q@p@< d4:g@f e4:q f4:h | }\n");
    assert_eq!(codes(&out), ["E0147"], "{:?}", out.diagnostics);
    let out = p("let m = score { | c4:g@< e4:q f4:h.@f | }\n");
    assert_eq!(codes(&out), ["E0147"], "{:?}", out.diagnostics);
    // In a repeated segment the next pass's first dynamic ends it.
    let out = p("let m = score { | c4:q@p d4:q@< e4:q f4:q | * 2 }\n");
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
}

#[test]
fn a_fermata_is_an_annotation_with_an_optional_factor() {
    let src = "let m = score { | c4:h d4:h@fermata | e4:w@fermata(3) | }\n";
    let out = p(src);
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    assert_eq!(fmt(src), src);
}

/// The AST of `out` as text with every span removed, so two parses of
/// differently laid out text can be compared.
fn without_spans(out: &ParseOutput) -> String {
    let text = format!("{:?}", out.file.items);
    let mut cleaned = String::new();
    let mut rest = text.as_str();
    while let Some(i) = rest.find("ByteSpan {") {
        cleaned.push_str(&rest[..i]);
        let j = rest[i..].find('}').expect("closed span");
        rest = &rest[i + j + 1..];
    }
    cleaned.push_str(rest);
    cleaned
}

#[test]
fn a_part_using_every_new_mark_formats_to_the_same_notation() {
    let src = "piece n\nmeter 4/4\nform a:4\npart d : Drums {\n  drums {\n    | kick:  x . . .   | x . x@flam . |\n    | snare: . . X@pp . | . . x  x@vel(70%) | * 2\n  }\n}\npart p {\n  score {\n    | c4:q@p@< d4:g e4:q   f4:h@f |1 g4:w@fermata |2 a4:w@fermata(1.5) | * 2\n  }\n}\n";
    let before = p(src);
    assert!(before.diagnostics.is_empty(), "{:?}", before.diagnostics);
    let formatted = fmt(src);
    let after = p(&formatted);
    assert_eq!(without_spans(&before), without_spans(&after), "{formatted}");
    assert!(
        formatted.contains("x@flam") && formatted.contains("X@pp"),
        "{formatted}"
    );
    assert!(
        formatted.contains("|1 g4:w@fermata |2 a4:w@fermata(1.5)"),
        "{formatted}"
    );
    assert!(formatted.contains("c4:q@p@< d4:g"), "{formatted}");
}
