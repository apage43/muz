#![allow(non_snake_case)]
//! Score notation: a `:x` glued to a note is an error rather than a second, muted note,
//! and pitches take double accidentals (`c##4`, `dbb4`).

use muz_syntax::{
    ExprKind, Item, ParseOutput, PitchAtom, ScoreItem, format_source, parse, parse_scientific_pitch,
};

fn p(src: &str) -> ParseOutput {
    let out = parse("t.mz", src);
    assert_eq!(out.cst.text(), src);
    out
}

fn codes(out: &ParseOutput) -> Vec<&str> {
    out.diagnostics.iter().map(|d| d.code.as_str()).collect()
}

fn items(out: &ParseOutput) -> Vec<&ScoreItem> {
    let Some(Item::Let(l)) = out.file.items.first() else {
        panic!("a let")
    };
    let ExprKind::Score(s) = &l.value.kind else {
        panic!("a score")
    };
    s.segments
        .iter()
        .flat_map(|g| &g.bars)
        .flat_map(|b| &b.items)
        .collect()
}

#[test]
fn X_syntax_a_glued_mute_after_a_note_chord_or_rest_is_an_error() {
    for (src, glued) in [
        ("let s = score { | c4:x c4:q c4:q | }\n", "c4:x"),
        ("let s = score { | [c4 e4]:x c4:q | }\n", "]:x"),
        ("let s = score { | r:x c4:q | }\n", "r:x"),
        ("let s = score { | x:x c4:q | }\n", "x:x"),
        // Glued after a duration, an annotation or a slur, and inside a chord.
        ("let s = score { | c4:q:x c4:q c4:h | }\n", "q:x"),
        ("let s = score { | [c4 e4]:q:x c4:h | }\n", "q:x"),
        ("let s = score { | r:q:x c4:h | }\n", "q:x"),
        ("let s = score { | c4:q@f:x c4:h | }\n", "f:x"),
        ("let s = score { | (c4:q d4:q):x c4:h | }\n", "):x"),
        ("let s = score { | [c4:x e4]:h c4:h | }\n", "c4:x"),
    ] {
        let out = p(src);
        assert_eq!(codes(&out), ["E0110"], "{src}: {:?}", out.diagnostics);
        let d = &out.diagnostics[0];
        assert_eq!(&src[d.span.start as usize..d.span.end as usize], ":x");
        assert!(src.contains(glued));
        assert!(d.message.contains("x:q"), "{}", d.message);
        // No muted note is invented from the `:x`.
        let mutes = items(&out)
            .iter()
            .filter(|i| {
                matches!(i, ScoreItem::Note { pitch, .. } if matches!(pitch.from, PitchAtom::Mute(_)))
            })
            .count();
        assert_eq!(mutes, usize::from(src.contains("| x:x")), "{src}");
    }
}

#[test]
fn X_syntax_a_muted_note_on_its_own_is_still_a_note() {
    let out = p("let s = score { | c4:q x:q x :x | }\n");
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    assert_eq!(items(&out).len(), 4);
    // After a barline, a slur opening or inside a chord's bracket, a `:x` is a muted note.
    let out = p("let s = score { |:x:q (:x:q c4:q) [:x c4]:h | }\n");
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    assert_eq!(items(&out).len(), 4);
}

#[test]
fn X_syntax_pitches_take_double_accidentals() {
    assert_eq!(parse_scientific_pitch("c##4"), Some(62.0));
    assert_eq!(parse_scientific_pitch("dbb4"), Some(60.0));
    assert_eq!(parse_scientific_pitch("bbb3"), Some(57.0));
    assert_eq!(parse_scientific_pitch("bb3"), Some(58.0));
    assert_eq!(parse_scientific_pitch("B##3"), Some(61.0));
    assert_eq!(parse_scientific_pitch("c###4"), None);

    let src = "let s = score { | c##4:q dbb4:q [f##4 bbb4]:h | }\n";
    let out = p(src);
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    let midis: Vec<f64> = items(&out)
        .iter()
        .flat_map(|i| match i {
            ScoreItem::Note { pitch, .. } => vec![pitch],
            ScoreItem::Chord { pitches, .. } => pitches.iter().collect(),
            _ => vec![],
        })
        .map(|g| match &g.from {
            PitchAtom::Scientific { midi, .. } => *midi,
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(midis, [62.0, 60.0, 67.0, 69.0]);
    let formatted = format_source("t.mz", src).expect("formats");
    assert_eq!(formatted, src);

    // In expressions, an uppercase spelling with a double accidental is a pitch too.
    let out = p("let x = [C##4, Ebb3]\n");
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    let Some(Item::Let(l)) = out.file.items.first() else {
        panic!()
    };
    let ExprKind::List(xs) = &l.value.kind else {
        panic!()
    };
    let got: Vec<f64> = xs
        .iter()
        .map(|e| match &e.kind {
            ExprKind::PitchLit { midi, .. } => *midi,
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(got, [62.0, 50.0]);
}

#[test]
fn chords_accept_per_tone_annotations() {
    let src = "piece t\npart p {\n  score {\n    | [d4@sul_d a4@lh_pizz]:h [a4@lh_pizz d4@sul_d@down]:h |\n  }\n}\n";
    let res = muz_syntax::parse("t.mz", src);
    assert!(
        res.diagnostics.is_empty(),
        "diagnostics: {:?}",
        res.diagnostics
    );
    let chords: Vec<_> = res
        .file
        .items
        .iter()
        .filter_map(|i| match i {
            Item::Part(p) => p.body.score.as_ref(),
            _ => None,
        })
        .flat_map(|s| &s.segments)
        .flat_map(|seg| &seg.bars)
        .flat_map(|b| &b.items)
        .filter_map(|it| match it {
            ScoreItem::Chord { pitches, .. } => Some(pitches),
            _ => None,
        })
        .collect();
    assert_eq!(chords.len(), 2);
    assert_eq!(chords[0].len(), 2);
    assert_eq!(chords[0][0].annotations.len(), 1);
    assert_eq!(chords[0][1].annotations.len(), 1);
    assert_eq!(chords[1][0].annotations.len(), 1);
    assert_eq!(chords[1][1].annotations.len(), 2);
}
