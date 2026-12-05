#![allow(non_snake_case)]
//! Parenthesized chord extensions in `harmony` text, including the spaced form.

use muz_syntax::{HarmonyAtom, Item, ParseOutput, parse};

fn p(src: &str) -> ParseOutput {
    let out = parse("t.mz", src);
    assert_eq!(out.cst.text(), src);
    out
}

fn chords(out: &ParseOutput) -> Vec<(String, Vec<u8>)> {
    out.file
        .items
        .iter()
        .filter_map(|i| match i {
            Item::Harmony(h) => Some(h),
            _ => None,
        })
        .flat_map(|h| h.bars.iter().flat_map(|b| b.atoms.iter()))
        .filter_map(|a| match a {
            HarmonyAtom::Chord(spec, _) => {
                Some((spec.symbol.clone(), spec.intervals_semitones.clone()))
            }
            _ => None,
        })
        .collect()
}

#[test]
fn parenthesized_extensions_parse_in_a_harmony_block() {
    let out = p("harmony a = | Am(add9) | G7(b9, #11) | C7(b9)/E Fmaj7 | * 2\n");
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    let got = chords(&out);
    assert_eq!(got[0], ("Am(add9)".to_owned(), vec![0, 3, 7, 14]));
    assert_eq!(
        got[1],
        ("G7(b9, #11)".to_owned(), vec![0, 4, 7, 10, 13, 18])
    );
    assert_eq!(got[2].0, "C7(b9)/E");
    assert_eq!(got[3].0, "Fmaj7");
    // The formatter keeps the spaced group as one chord.
    let src = "harmony a = | G7(b9, #11) | C |\n";
    let formatted = muz_syntax::format_source("t.mz", src).expect("formats");
    assert!(formatted.contains("G7(b9, #11)"), "{formatted}");
    assert_eq!(chords(&p(&formatted))[0].0, "G7(b9, #11)");
}

#[test]
fn an_unclosed_group_is_one_error_on_the_chord() {
    let out = p("harmony a = | Cm(add9 | G |\n");
    let codes: Vec<_> = out.diagnostics.iter().map(|d| d.code.as_str()).collect();
    assert_eq!(codes, vec!["E0106"], "{:?}", out.diagnostics);
    assert!(out.diagnostics[0].message.contains("unclosed"));
    // The span covers the chord, not the spaces before the bar line.
    let span = out.diagnostics[0].span;
    assert_eq!(
        &out.cst.text()[span.start as usize..span.end as usize],
        "Cm(add9"
    );
}
