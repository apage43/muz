#![allow(non_snake_case)]
//! One negative test per parser diagnostic code, and a losslessness property test over
//! mutated (mostly malformed) input.

mod S_parser_common;

use S_parser_common as corpus;
use muz_syntax::parse;

/// Each case must produce its code, stay lossless, and stay within a few diagnostics.
const CASES: &[(&str, &str, &str)] = &[
    ("E0001", "old.muz", "let a = 1\n"),
    ("E0002", "t.mz", "let a = phrase(\"e4 q\")\n"),
    ("E0100", "t.mz", "let a = 1\n/* never closed\n"),
    ("E0101", "t.mz", "asset kick \"kick.wav\"\n"),
    ("E0102", "t.mz", "$\n"),
    ("E0103", "t.mz", "meter 4/3\n"),
    ("E0104", "t.mz", "tempo 120Hz\n"),
    ("E0105", "t.mz", "key C funky\n"),
    ("E0106", "t.mz", "harmony a = | Cxyz |\n"),
    ("E0107", "t.mz", "patch p() : Synth { out 0 }\n"),
    ("E0108", "t.mz", "part p : Banjo { score { | c4:w | } }\n"),
    ("E0109", "t.mz", "part p { foo }\n"),
    ("E0110", "t.mz", "let p = score { | c4:w $ | }\n"),
    ("E0111", "t.mz", "let p = score { | c4:w@ | }\n"),
    ("E0112", "t.mz", "let d = drums { | kick: x y x x | }\n"),
    ("E0113", "t.mz", "track t = master\n"),
    ("E0114", "t.mz", "let x = )\n"),
    ("E0120", "t.mz", "gate vocal: range(G3..F5)\n"),
    ("E0130", "t.mz", "let s = \"open\nlet t = 1\n"),
    ("E0131", "t.mz", "fn f() {\n  1\n"),
    ("E0132", "t.mz", "let G#2 = 1\n"),
    ("E0133", "t.mz", "let with = 1\n"),
    ("E0134", "t.mz", "let r = { 36: \"kick\" }\n"),
    ("E0135", "t.mz", "let x = <= 3\n"),
    ("E0136", "t.mz", "part p { lyrics \"a\"\n lyrics \"b\" }\n"),
    (
        "E0137",
        "t.mz",
        "part v : Vocal(tone = \"x\") { score { | c4:w | } }\n",
    ),
    ("E0138", "t.mz", "form a:0\n"),
    ("E0139", "t.mz", "meter 4/4, a [bar 2..3]: 3/4\n"),
    ("E0141", "t.mz", "fn f(a) {\n  let b = a\n  -1\n  b\n}\n"),
    ("E0141", "t.mz", "let a = 1\n  * 2\n"),
    ("E0142", "t.mz", "fn f(a, b) { a b }\n"),
    ("E0143", "t.mz", "let s = score { | b#9:q | }\n"),
    (
        "E0144",
        "t.mz",
        "override a / p [bars 1..2, incoming = cut] { score { | c4:w | } }\n",
    ),
];

#[test]
fn every_parser_error_site_has_a_negative_case() {
    for &(code, path, src) in CASES {
        let out = parse(path, src);
        assert_eq!(out.cst.text(), src, "{code}: lossless");
        let codes: Vec<&str> = out.diagnostics.iter().map(|d| d.code.as_str()).collect();
        assert!(codes.contains(&code), "{code}: got {:?}", out.diagnostics);
        assert!(
            codes.len() <= 3,
            "{code}: too many diagnostics {:?}",
            out.diagnostics
        );
        for d in &out.diagnostics {
            assert!(
                d.span.start <= d.span.end && d.span.end as usize <= src.len(),
                "{code}: span {d:?}"
            );
        }
    }
    // E0140 (nesting depth) is covered by S_parser_recovery, E0150 (tree depth of a long
    // chain) by X_syntax_long_chains.
}

#[test]
fn drum_lane_missing_colon_is_reported() {
    let out = parse("t.mz", "let d = drums { | kick x x | }\n");
    assert!(
        out.diagnostics.iter().any(|d| d.code == "E0112"),
        "{:?}",
        out.diagnostics
    );
}

/// Small deterministic generator so the property test needs no extra dependency.
struct XorShift(u64);

impl XorShift {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

const INSERTS: &[&str] = &[
    "{", "}", "(", ")", "[", "]", "|", "\"", "/*", "*/", "//", "#", "#{", "@", ":", ";", ".", ",",
    "=", "<", ">", "-", "+", "%", "~", "^", " ", "\n", "é", "\u{266f}", "let ", "part ", "C1",
    "1e", "0", "fn(", "score {", "drums {",
];

fn floor_char_boundary(s: &str, mut i: usize) -> usize {
    i = i.min(s.len());
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn mutate(src: &str, rng: &mut XorShift) -> String {
    let mut s = src.to_owned();
    for _ in 0..1 + rng.below(3) {
        let at = floor_char_boundary(&s, rng.below(s.len() + 1));
        match rng.below(4) {
            0 => {
                let end = floor_char_boundary(&s, at + 1 + rng.below(6));
                s.replace_range(at..end, "");
            }
            1 | 2 => s.insert_str(at, INSERTS[rng.below(INSERTS.len())]),
            _ => s.truncate(at),
        }
    }
    s
}

#[test]
fn mutated_input_never_panics_and_stays_lossless() {
    let mut rng = XorShift(0x9e37_79b9_7f4a_7c15);
    let mut sources: Vec<String> = corpus::shipped_mz_files()
        .iter()
        .map(|p| std::fs::read_to_string(p).unwrap())
        .collect();
    assert!(!sources.is_empty());
    // Keep large pack tables from dominating the run time.
    for s in &mut sources {
        let cut = floor_char_boundary(s, 6000);
        s.truncate(cut);
    }
    let mut worst = (0usize, String::new());
    for src in &sources {
        for _ in 0..40 {
            let m = mutate(src, &mut rng);
            let out = parse("m.mz", &m);
            assert_eq!(
                out.cst.text(),
                m,
                "CST not lossless for mutated input:\n{m}"
            );
            for d in &out.diagnostics {
                assert!(d.span.end as usize <= m.len() && d.span.start <= d.span.end);
            }
            if out.diagnostics.len() > worst.0 {
                let shown: Vec<String> = out
                    .diagnostics
                    .iter()
                    .take(12)
                    .map(|d| {
                        let line = m[..d.span.start as usize].matches('\n').count() + 1;
                        format!("{} line {line}: {}", d.code, d.message)
                    })
                    .collect();
                worst = (out.diagnostics.len(), shown.join("\n"));
            }
        }
    }
    // A handful of random edits must not explode into per-token cascades.
    assert!(
        worst.0 <= 12,
        "a mutated file produced {} diagnostics:\n{}",
        worst.0,
        worst.1
    );
}
