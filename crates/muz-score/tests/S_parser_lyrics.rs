#![allow(non_snake_case)]
//! `lyrics` takes any string expression, so several vocal parts can share one text.

use muz_score::compile_source_str;

const HEAD: &str = "piece lyric_expr\nmeter 4/4\ntempo 120bpm\nkey C major\nform verse:1\n";

fn syllable_texts(body: &str) -> Vec<String> {
    let src = format!("{HEAD}{body}");
    let ws = compile_source_str("lyric_expr.mz", &src).expect("compiles");
    ws.parts["vox"]
        .score
        .syllables
        .iter()
        .map(|s| s.text.clone())
        .collect()
}

fn part(lyrics: &str) -> String {
    format!(
        "part vox in verse : Vocal(voice = \"alto\", mode = Melody) {{\n  score {{ | c4:q d4:q e4:q f4:q | }}\n  lyrics {lyrics}\n}}\ntrack t = vox -> vocal.synth() -> master\n"
    )
}

#[test]
fn lyrics_accepts_a_shared_let_and_string_concatenation() {
    let literal = syllable_texts(&part("\"one two red blue\""));
    assert_eq!(literal.len(), 4, "{literal:?}");
    let shared = syllable_texts(&format!(
        "let chorus = \"one two red blue\"\n{}",
        part("chorus")
    ));
    assert_eq!(shared, literal);
    let joined = syllable_texts(&format!(
        "let first = \"one two\"\n{}",
        part("first + \" red blue\"")
    ));
    assert_eq!(joined, literal);
}

#[test]
fn a_lyrics_literal_laid_out_over_several_lines_aligns_like_one_line() {
    let one_line = syllable_texts(&part("\"one two red blue\""));
    let split = syllable_texts(&part("\"one two\n    red blue\""));
    assert_eq!(split, one_line);
}

#[test]
fn lyrics_naming_an_undefined_binding_are_an_error_not_sung_as_text() {
    // A misspelled shared-text name used to be sung as the word `chrous`.
    let src = format!(
        "{HEAD}let chorus = \"one two red blue\"\n{}",
        part("chrous")
    );
    let errs = compile_source_str("lyric_expr.mz", &src).expect_err("undefined name fails");
    assert!(
        errs.iter()
            .any(|d| d.code == "E0320" && d.message.contains("undefined name `chrous`")),
        "{errs:?}"
    );
}

#[test]
fn lyrics_that_are_not_a_string_are_an_error() {
    let src = format!("{HEAD}{}", part("42"));
    let errs = compile_source_str("lyric_expr.mz", &src).expect_err("non-string lyrics fail");
    assert!(
        errs.iter()
            .any(|d| d.message.contains("`lyrics` expects a string")),
        "{errs:?}"
    );
}

#[test]
fn a_pattern_part_takes_lyrics_like_a_block() {
    let kind = "Vocal(voice = \"alto\", mode = Melody)";
    let compile = |body: &str| {
        let src = format!(
            "piece lyric_expr\nmeter 4/4\ntempo 120bpm\nform verse:2 chorus:2 verse:2 chorus:2\n\
             {body}track t = vox -> vocal.synth() -> master\n"
        );
        let ws = compile_source_str("lyric_expr.mz", &src).unwrap_or_else(|e| panic!("{e:#?}"));
        let codes: Vec<String> = ws.warnings.iter().map(|d| d.code.to_string()).collect();
        let part = &ws.parts["vox"];
        (part.score.syllables.clone(), codes)
    };
    let bars = "score { | c4:q d4:q (e4:q f4:q) | g4:h r:h | }";
    let words = "lyrics \"wa- ter ooh ~ | home\"";
    let block = compile(&format!(
        "part vox in chorus : {kind} {{\n {bars}\n {words}\n}}\n"
    ));
    let pattern = compile(&format!(
        "let tune = {bars}\npart vox in chorus : {kind} = tune {words}\n"
    ));
    assert_eq!(block.0.len(), 8, "{:?}", block.0);
    assert_eq!(pattern, block);

    // A tune with a pickup: spliced into a written bar it overfills that bar, so `|` finds
    // the barlines of the form only without the splice.
    let pickup = "let tune = seq([note(G4, 1beats), score { | c4:q d4:q e4:q f4:q | g4:w | }])\n";
    let words = "lyrics \"oh wa- ter ~ ooh home\"";
    let place = format!("part vox in chorus [pickup = 1beats] : {kind}");
    let spliced = compile(&format!(
        "{pickup}{place} {{\n score {{ #{{tune}} }}\n {words}\n}}\n"
    ));
    let direct = compile(&format!("{pickup}{place} = tune\n  {words}\n"));
    assert!(spliced.1.iter().any(|c| c == "W0301"), "{:?}", spliced.1);
    assert!(direct.1.is_empty(), "{:?}", direct.1);
    assert_eq!(direct.0, spliced.0);
    let words = "lyrics \"oh | wa- ter ~ ooh | home\"";
    let barred = compile(&format!("{pickup}{place} = tune {words}\n"));
    assert_eq!(barred, direct);
}

#[test]
fn lyric_bars_after_a_pickup_are_the_bars_the_music_is_written_in() {
    let kind = "Vocal(voice = \"alto\", mode = Melody)";
    // Each word with the quarter it is sung on.
    let sung = |form: &str, body: &str| {
        let src = format!(
            "piece lyric_expr\ntempo 120bpm\nform {form}\n\
             {body}track t = vox -> vocal.synth() -> master\n"
        );
        let ws = compile_source_str("lyric_expr.mz", &src).unwrap_or_else(|e| panic!("{e:#?}"));
        assert!(ws.warnings.is_empty(), "{body}: {:#?}", ws.warnings);
        (ws.parts["vox"].score.syllables.iter())
            .map(|s| format!("{}@{}", s.text, s.span.start.0 / 960_000))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let bars = "score { | g4:q c4:h d4:q | e4:w | }";
    let words = "lyrics \"oh la li | home\"";
    let place = format!("part vox in c [pickup = 1beats] : {kind}");
    let written = "oh@7 la@8 li@10 home@11";
    for body in [
        format!("{place} {{ {bars} {words} }}\n"),
        format!("{place} = {bars} {words}\n"),
        format!("let tune = {bars}\n{place} = tune.transpose(2) {words}\n"),
        format!("let tune = {bars}\n{place} = seq([tune]) {words}\n"),
    ] {
        assert_eq!(sung("i:2 c:2", &body), written, "{body}");
    }
    // A pickup before the score has the form's barline after it.
    let joined = "seq([note(G4, 1beats), score { | c4:h d4:h | e4:w | }])";
    assert_eq!(
        sung(
            "i:2 c:2",
            &format!("{place} = {joined} lyrics \"oh | la li | home\"\n")
        ),
        "oh@7 la@8 li@10 home@12"
    );
    // A slice is a span in beats, also over the whole score.
    let form = "lyrics \"oh | la li home\"";
    let slice = format!("let tune = {bars}\n{place} = tune.slice(0beats, 8beats) {form}\n");
    assert_eq!(sung("i:2 c:2", &slice), written);
    // A stack keeps the bars its scores share.
    let stack = |low: &str, words: &str| {
        let body = format!("let tune = {bars}\n{place} = stack([tune, {low}]) {words}\n");
        sung("i:2 c:2", &body)
    };
    assert_eq!(stack("tune.transpose(4)", words), written);
    assert_eq!(stack("score { | r:w | }", form), written);
    // One tune, with and without a pickup.
    let body = format!(
        "let tune = {bars}\n{place} = tune {words}\npart vox in d : {kind} = tune {words}\n"
    );
    assert_eq!(
        sung("i:2 c:2 d:2", &body),
        format!("{written} oh@16 la@17 li@19 home@20")
    );
    // Each written bar is as long as the bar of the form it starts in: here 3/4, then 4/4.
    let body = format!(
        "{place} {{ score {{ | g4:q c4:h | d4:h e4:h | f4:h. r:q | }} lyrics \"oh la | li my | home\" }}\n"
    );
    assert_eq!(
        sung("i:2 c:3\nmeter 4/4, i: 3/4", &body),
        "oh@5 la@6 li@8 my@10 home@12"
    );
}

#[test]
fn a_take_is_a_plain_whole_number() {
    for (wrong, code) in [("true", "E0356"), ("2beats", "E0356"), ("50%", "E0356")] {
        let src = format!(
            "{HEAD}part vox in verse : Vocal(voice = \"alto\", mode = Melody) {{\n\
             score {{ | c4:w | }}\n lyrics \"ooh\"\n with {{ take: {wrong} }}\n}}\n\
             track t = vox -> vocal.synth() -> master\n"
        );
        let errs = compile_source_str("lyric_expr.mz", &src).unwrap_err();
        assert!(errs.iter().any(|d| d.code == code), "{wrong}: {errs:?}");
        let src = src
            .replace(&format!("with {{ take: {wrong} }}"), "")
            .replace("vocal.synth()", &format!("vocal.synth(take = {wrong})"));
        let errs = compile_source_str("lyric_expr.mz", &src).unwrap_err();
        assert!(errs.iter().any(|d| d.code == "E0327"), "{wrong}: {errs:?}");
    }
}

#[test]
fn lyrics_on_a_pattern_part_are_checked_and_published() {
    let part = |lyrics: &str| {
        format!(
            "{HEAD}let tune = score {{ | c4:q d4:q e4:q f4:q | }}\n\
             part vox in verse : Vocal(voice = \"alto\", mode = Melody) = tune lyrics {lyrics}\n\
             track t = vox -> vocal.synth() -> master\n"
        )
    };
    let short = compile_source_str("lyric_expr.mz", &part("\"one two three\"")).unwrap();
    assert!(short.warnings.iter().any(|d| d.code == "W0302"));

    let shared = format!(
        "{}let words = \"one two red blue\"\ncheck part_lyrics(vox) == words\n",
        part("words")
    );
    let ws = compile_source_str("lyric_expr.mz", &shared).unwrap();
    assert!(
        ws.check_assertions.iter().all(|c| c.passed),
        "{:?}",
        ws.check_assertions
    );
    assert_eq!(ws.check_assertions.len(), 1);

    let errs = compile_source_str("lyric_expr.mz", &part("wrods")).unwrap_err();
    assert!(errs.iter().any(|d| d.code == "E0320"), "{errs:?}");
}
