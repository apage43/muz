//! The live query database: memoised per-declaration analysis that survives edits to
//! comments, whitespace and lines above a declaration, and always equals a cold analysis.

#![allow(non_snake_case)]

use muz_sema::{QueryDb, hash_item, item_fingerprint};
use muz_syntax::parse;
use muz_types::{ByteSpan, DefId};

const BASE: &str = r#"piece probe

asset kick_wav = "kick.wav"
let cut: Freq = 1.8kHz
let bad_sum = 440Hz + 10ms
fn twice(x: Freq) : Freq { x * 2 }

patch tone(cutoff: Freq = 1.2kHz) : Instrument {
  node o = osc.saw(note.freq)
  node f = filter.svf_lp(o, cutoff, q = 0.7)
  out stereo(f * env.adsr(5ms, 80ms, 60%, 120ms))
}

part lead : Poly {
  score { | c4:q d4:q e4:q f4:q | }
}

track t = lead -> tone() -> master
"#;

/// The Debug text of a fresh analysis: the reference every warm result must equal.
fn cold(src: &str) -> String {
    format!("{:?}", QueryDb::check_source_once("probe.mz", src))
}

fn warm(db: &mut QueryDb, src: &str) -> String {
    format!("{:?}", db.set_source("probe.mz", src))
}

fn span_of_code(db: &QueryDb, code: &str) -> ByteSpan {
    db.get_analysis("probe.mz")
        .unwrap()
        .diagnostics
        .iter()
        .find(|d| d.code == code)
        .unwrap_or_else(|| panic!("no {code}"))
        .span
}

#[test]
fn W_query_whitespace_edit_above_recomputes_nothing_and_rebases_diagnostics() {
    let mut db = QueryDb::new();
    assert_eq!(warm(&mut db, BASE), cold(BASE));
    let before = db.re_eval_count();
    let old = span_of_code(&db, "E0201");

    let edited = BASE.replacen("let cut", "\n\n   \n\t\nlet cut", 1);
    assert_eq!(warm(&mut db, &edited), cold(&edited));
    assert_eq!(
        db.re_eval_count(),
        before,
        "whitespace above must not recompute"
    );
    let new = span_of_code(&db, "E0201");
    assert_eq!(
        new.start,
        old.start + 8,
        "diagnostic follows its declaration"
    );
    assert_eq!(
        &edited[new.start as usize..new.end as usize],
        "440Hz + 10ms"
    );
}

#[test]
fn W_query_comment_edit_above_recomputes_nothing() {
    let mut db = QueryDb::new();
    warm(&mut db, BASE);
    let before = db.re_eval_count();
    let edited = format!(
        "// header comment\n/* block\n comment */\n{}",
        BASE.replacen("patch tone", "// about the patch\npatch tone", 1)
    );
    assert_eq!(warm(&mut db, &edited), cold(&edited));
    assert_eq!(db.re_eval_count(), before, "comments must not recompute");
}

#[test]
fn W_query_line_shift_by_a_new_declaration_recomputes_only_that_declaration() {
    let mut db = QueryDb::new();
    warm(&mut db, BASE);
    db.take_log();
    let edited = BASE.replacen(
        "part lead",
        "part pad : Poly {\n  score { | c3:w | }\n}\n\npart lead",
        1,
    );
    assert_eq!(warm(&mut db, &edited), cold(&edited));
    let log = db.take_log();
    assert_eq!(log.reparsed, vec!["probe.mz".to_owned()]);
    let names: Vec<_> = log.recomputed.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(names, vec!["pad"]);
}

#[test]
fn W_query_unchanged_text_is_not_parsed_again() {
    let mut db = QueryDb::new();
    warm(&mut db, BASE);
    db.take_log();
    warm(&mut db, BASE);
    let log = db.take_log();
    assert!(
        log.reparsed.is_empty() && log.recomputed.is_empty(),
        "{log:?}"
    );
}

#[test]
fn W_query_editing_a_let_recomputes_it_and_only_its_readers() {
    let mut db = QueryDb::new();
    warm(&mut db, BASE);
    db.take_log();
    let edited = BASE.replace(
        "let cut: Freq = 1.8kHz",
        "let cut: Freq = 2.4kHz\nlet user = cut * 1",
    );
    assert_eq!(warm(&mut db, &edited), cold(&edited));
    let mut names: Vec<_> = db
        .take_log()
        .recomputed
        .into_iter()
        .map(|r| r.name)
        .collect();
    names.sort();
    // `user` is new; `cut` changed. The patch does not read `cut`, so it is reused.
    assert_eq!(names, vec!["cut".to_owned(), "user".to_owned()]);
}

#[test]
fn W_query_whitespace_inside_a_declaration_with_a_diagnostic_is_recomputed_exactly() {
    let mut db = QueryDb::new();
    warm(&mut db, BASE);
    let before = db.re_eval_count();
    // Same meaning, different layout inside the declaration that carries E0201.
    let edited = BASE.replace("440Hz + 10ms", "440Hz   +   10ms");
    assert_eq!(warm(&mut db, &edited), cold(&edited));
    assert_eq!(db.re_eval_count(), before + 1);
    let span = span_of_code(&db, "E0201");
    assert_eq!(
        &edited[span.start as usize..span.end as usize],
        "440Hz   +   10ms"
    );

    // Inside a clean declaration the memo is still used.
    let before = db.re_eval_count();
    let edited2 = edited.replace("{ x * 2 }", "{   x   *   2   }");
    assert_eq!(warm(&mut db, &edited2), cold(&edited2));
    assert_eq!(db.re_eval_count(), before);

    // Except a patch: its program maps each instruction to its source span.
    let edited3 = edited2.replace(
        "node o = osc.saw(note.freq)",
        "node o   =   osc.saw( note.freq )",
    );
    assert_eq!(warm(&mut db, &edited3), cold(&edited3));
    assert_eq!(db.re_eval_count(), before + 1);
}

#[test]
fn W_query_stale_parse_errors_are_not_kept_after_the_fix() {
    let broken = format!("{BASE}\nlet = = 3\n");
    let mut db = QueryDb::new();
    warm(&mut db, &broken);
    assert!(
        !db.get_analysis("probe.mz").unwrap().diagnostics.is_empty(),
        "the broken text has a diagnostic"
    );
    assert_eq!(warm(&mut db, BASE), cold(BASE));
}

#[test]
fn W_query_a_later_asset_changes_an_earlier_reader() {
    // `fn load` reads `late`, which only becomes an asset when the asset is added below.
    let without = "fn load() { late }\nlet x = 1\n";
    let with = "fn load() { late }\nlet x = 1\nasset late = \"a.wav\"\n";
    let mut db = QueryDb::new();
    warm(&mut db, without);
    assert!(db.get_analysis("probe.mz").unwrap().fn_effects["load"].is_pure());
    assert_eq!(warm(&mut db, with), cold(with));
    assert!(db.get_analysis("probe.mz").unwrap().fn_effects["load"].uses_asset);
    assert_eq!(warm(&mut db, without), cold(without));
}

#[test]
fn W_query_files_are_independent_and_can_be_dropped() {
    let mut db = QueryDb::new();
    db.set_source("a.mz", BASE);
    db.set_source("b.mz", "let y = 2\n");
    db.take_log();
    db.set_source("b.mz", "let y = 3\n");
    let log = db.take_log();
    assert_eq!(log.reparsed, vec!["b.mz".to_owned()]);
    assert!(log.recomputed.iter().all(|r| r.file == "b.mz"));
    db.retain_files(|f| f == "a.mz");
    assert_eq!(db.files().collect::<Vec<_>>(), vec!["a.mz"]);
    assert!(db.source("b.mz").is_none());
}

#[test]
fn W_query_generations_drop_files_that_left_the_project() {
    let mut db = QueryDb::new();
    db.start_generation();
    db.set_source("a.mz", "let a = 1\n");
    db.set_source("b.mz", "let b = 1\n");
    assert!(db.drop_stale_files().is_empty());
    db.start_generation();
    db.set_source("a.mz", "let a = 1\n");
    assert_eq!(db.drop_stale_files(), vec!["b.mz".to_owned()]);
    // A generation in which nothing was set (a failed load) keeps the memo.
    db.start_generation();
    assert!(db.drop_stale_files().is_empty());
    assert_eq!(db.files().collect::<Vec<_>>(), vec!["a.mz"]);
}

#[test]
fn W_query_semantic_hash_ignores_spans_and_sees_every_field() {
    let a = parse("a.mz", "pickup 1beats\n").file.items[0].clone();
    let b = parse("a.mz", "\n\n   pickup    1beats\n").file.items[0].clone();
    assert_eq!(hash_item(&a), hash_item(&b));
    assert_ne!(item_fingerprint(&a).layout, item_fingerprint(&b).layout);
    // Pickup and mute shared a hash tag once; different kinds never collide now.
    let m = parse("a.mz", "mute t during 1beats\n").file.items[0].clone();
    assert_ne!(hash_item(&a), hash_item(&m));
    for (x, y) in [
        ("let a = 1", "let a = 2"),
        ("let a = 1", "pub let a = 1"),
        ("let a = 1Hz", "let a = 1ms"),
        ("let a: Freq = 1Hz", "let a: Hz = 1Hz"),
        ("let a = f(x = 1)", "let a = f(y = 1)"),
        (
            "override v / p [bars 1..2] { score { | c4:w | } }",
            "override v / p [bars 1..3] { score { | c4:w | } }",
        ),
        (
            "part p : Poly { score { | c4:q d4:q e4:h | } }",
            "part p : Poly { score { | c4:q d4:q( e4:h) | } }",
        ),
    ] {
        let x = parse("a.mz", x).file.items[0].clone();
        let y = parse("a.mz", y).file.items[0].clone();
        assert_ne!(hash_item(&x), hash_item(&y), "{x:?}");
    }
    let f = item_fingerprint(&parse("a.mz", "let a = b + c.d * f(e)").file.items[0]);
    let reads: Vec<_> = f.reads.iter().map(String::as_str).collect();
    assert_eq!(reads, vec!["b", "c", "e", "f"]);
}

#[test]
fn W_query_def_ids_survive_line_shifts() {
    let mut db = QueryDb::new();
    let ids = |db: &QueryDb| -> Vec<DefId> {
        db.get_analysis("probe.mz")
            .unwrap()
            .decls
            .iter()
            .map(|d| d.def_id)
            .collect()
    };
    warm(&mut db, BASE);
    let first = ids(&db);
    warm(&mut db, &format!("\n\n// moved\n{BASE}"));
    assert_eq!(ids(&db), first);
}

/// A small deterministic generator (xorshift64*), so the property test needs no crate.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn pick<'a>(&mut self, xs: &'a [&'a str]) -> &'a str {
        xs[self.below(xs.len())]
    }
}

/// Declarations the generator draws from: clean ones, ones with diagnostics, ones that
/// read each other, and a patch.
const POOL: &[&str] = &[
    "let cut: Freq = 1.8kHz",
    "let cut: Freq = 2kHz",
    "let gain = -3dB",
    "let mix = cut * 2",
    "let bad = 440Hz + 10ms",
    "let worse: Freq = 500ms",
    "let typo: Freqq = 1Hz",
    "asset kick = \"kick.wav\"",
    "fn grab() { kick }",
    "fn human() { humanize(12ms) }",
    "fn scale(x: Freq) : Freq { x * 2 }",
    "fn wrong(x: Freq) : Seconds { x }",
    "patch tone(c: Freq = 1.2kHz) : Instrument {\n  node o = osc.saw(note.freq)\n  node f = filter.svf_lp(o, c, q = 0.7)\n  out stereo(f * env.adsr(5ms, 80ms, 60%, 120ms))\n}",
    "patch uses_cut() : Instrument {\n  node o = osc.saw(cut)\n  out stereo(o)\n}",
    "patch broken() : Instrument {\n  let s = osc.saw(note.freq)\n  out stereo(s)\n}",
    "part lead : Poly {\n  score { | c4:q d4:q e4:q f4:q | }\n}",
    "part lead : Poly {\n  score { | c4:q d4:q@glide(10Hz) e4:h | }\n}",
    "automate t.cutoff in verse [bars 1..4]: 440Hz -> 100ms smooth",
    "check t: range(C3..C6)",
    "let = = 3",
];

const TRIVIA: &[&str] = &["\n", "  ", "\n\n", "// note\n", "/* c */ ", "\t"];

fn render(decls: &[String]) -> String {
    let mut s = String::from("piece prop\n");
    for d in decls {
        s.push_str(d);
        s.push('\n');
    }
    s
}

#[test]
fn W_query_property_warm_analysis_after_random_edits_equals_cold() {
    for seed in 1..=12u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let mut decls: Vec<String> = (0..6).map(|_| rng.pick(POOL).to_owned()).collect();
        let mut db = QueryDb::new();
        for step in 0..40 {
            match rng.below(6) {
                // Trivia somewhere before a declaration.
                0 | 1 => {
                    let i = rng.below(decls.len());
                    let t = rng.pick(TRIVIA);
                    decls[i] = format!("{t}{}", decls[i]);
                }
                // Replace a declaration.
                2 => {
                    let i = rng.below(decls.len());
                    decls[i] = rng.pick(POOL).to_owned();
                }
                // Insert one.
                3 => {
                    let i = rng.below(decls.len() + 1);
                    decls.insert(i, rng.pick(POOL).to_owned());
                }
                // Remove one.
                4 if decls.len() > 1 => {
                    let i = rng.below(decls.len());
                    decls.remove(i);
                }
                // Swap two.
                _ => {
                    let (i, j) = (rng.below(decls.len()), rng.below(decls.len()));
                    decls.swap(i, j);
                }
            }
            let src = render(&decls);
            assert_eq!(
                warm(&mut db, &src),
                cold(&src),
                "seed {seed} step {step}:\n{src}"
            );
        }
    }
}
