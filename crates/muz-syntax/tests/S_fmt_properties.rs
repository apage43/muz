//! Formatter properties: `mz fmt` never changes meaning and never emits text that
//! fails to parse. Checked on every shipped `.mz` file and on generated inputs.

use std::path::{Path, PathBuf};

use muz_syntax::{SourceFile, format_cst, format_source, parse};
use serde_json::Value;

// ----------------------------------------------------------------------------
// Helpers
// ----------------------------------------------------------------------------

/// The AST with every `ByteSpan` (`{start, end}`) erased.
fn spanless(file: &SourceFile) -> Value {
    fn erase(v: &mut Value) {
        let is_span = v.as_object().is_some_and(|m| {
            m.len() == 2
                && m.get("start").is_some_and(Value::is_u64)
                && m.get("end").is_some_and(Value::is_u64)
        });
        if is_span {
            *v = Value::Null;
            return;
        }
        match v {
            Value::Array(xs) => xs.iter_mut().for_each(erase),
            Value::Object(m) => m.values_mut().for_each(erase),
            _ => {}
        }
    }
    let mut v = serde_json::to_value(file).expect("AST serializes");
    erase(&mut v);
    v
}

/// Asserts the formatter properties for a source that parses cleanly, and returns
/// the formatted text.
fn assert_fmt_properties(label: &str, src: &str) -> String {
    let parsed = parse("probe.mz", src);
    assert!(
        parsed.diagnostics.is_empty(),
        "{label}: input must parse cleanly: {:?}",
        parsed.diagnostics
    );
    let formatted = format_source("probe.mz", src)
        .unwrap_or_else(|d| panic!("{label}: formatter refused: {d:?}\n--- input ---\n{src}"));
    let reparsed = parse("probe.mz", &formatted);
    assert!(
        reparsed.diagnostics.is_empty(),
        "{label}: formatted text must parse: {:?}\n--- formatted ---\n{formatted}",
        reparsed.diagnostics
    );
    assert_eq!(
        spanless(&parsed.file),
        spanless(&reparsed.file),
        "{label}: AST changed\n--- input ---\n{src}\n--- formatted ---\n{formatted}"
    );
    let twice = format_source("probe.mz", &formatted)
        .unwrap_or_else(|d| panic!("{label}: second pass refused: {d:?}"));
    assert_eq!(
        formatted, twice,
        "{label}: not idempotent\n--- input ---\n{src}"
    );
    // The unchecked CST entry point agrees with the checked one.
    assert_eq!(
        format_cst(&parsed.cst),
        formatted,
        "{label}: format_cst differs"
    );
    formatted
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn shipped_mz_files() -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for e in entries {
            let p = e.expect("dir entry").path();
            if p.is_dir() {
                walk(&p, out);
            } else if p.extension().is_some_and(|x| x == "mz") {
                out.push(p);
            }
        }
    }
    let root = repo_root();
    let mut files = Vec::new();
    for d in ["std", "packs", "examples"] {
        walk(&root.join(d), &mut files);
    }
    files.sort();
    files
}

/// Small deterministic PRNG (xorshift64*), so generated cases are reproducible.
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
    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
    fn pick<'a>(&mut self, xs: &[&'a str]) -> &'a str {
        xs[self.below(xs.len())]
    }
}

/// Rewrites the whitespace of `src`: widens runs of spaces, re-indents lines and
/// adds blank lines; with `glue_pct` / `split_pct` it also deletes inline
/// whitespace or inserts a space between glued tokens. The result may or may not
/// parse, and may parse differently from `src`; callers only use variants that
/// parse cleanly.
fn perturb_whitespace(src: &str, rng: &mut Rng, glue_pct: usize, split_pct: usize) -> String {
    let parsed = parse("probe.mz", src);
    let mut out = String::with_capacity(src.len() * 2);
    let mut at_line_start = true;
    let mut prev_code = false;
    for tok in parsed.cst.tokens() {
        use muz_syntax::SyntaxKind as K;
        match tok.kind {
            K::Whitespace => {
                if at_line_start {
                    // Re-indent arbitrarily.
                    let n = rng.below(7);
                    out.push_str(&" ".repeat(n));
                } else if rng.chance(glue_pct) {
                    // Glue the neighbours together.
                } else {
                    out.push_str(rng.pick(&[" ", "  ", "\t", "   "]));
                }
            }
            K::Newline => {
                out.push('\n');
                if rng.chance(10) {
                    out.push('\n');
                }
                at_line_start = true;
                prev_code = false;
                continue;
            }
            _ => {
                if at_line_start && rng.chance(30) {
                    out.push_str(&" ".repeat(rng.below(5)));
                } else if prev_code && rng.chance(split_pct) {
                    out.push(' ');
                }
                out.push_str(&tok.text);
                prev_code = !tok.kind.is_trivia();
            }
        }
        at_line_start = false;
    }
    out
}

// ----------------------------------------------------------------------------
// Shipped corpus
// ----------------------------------------------------------------------------

#[test]
fn s_fmt_every_shipped_file_keeps_its_meaning_and_is_a_fixed_point_after_one_pass() {
    let files = shipped_mz_files();
    assert!(
        files.len() >= 20,
        "expected the shipped std/packs/examples corpus, found {}",
        files.len()
    );
    let mut would_change = Vec::new();
    for f in &files {
        let src = std::fs::read_to_string(f).expect("read shipped file");
        let label = f
            .strip_prefix(repo_root())
            .unwrap_or(f)
            .display()
            .to_string();
        let formatted = assert_fmt_properties(&label, &src);
        if formatted != src {
            would_change.push(label);
        }
    }
    // Every shipped file must already be exactly what `mz fmt` writes, so a layout
    // regression in the formatter (or an unformatted edit) fails here.
    assert!(
        would_change.is_empty(),
        "shipped files not in canonical `mz fmt` layout: {would_change:?}"
    );
}

#[test]
fn s_fmt_whitespace_perturbed_shipped_files_keep_their_meaning() {
    let mut rng = Rng(0x5eed_f00d_1234_5678);
    let mut checked = 0usize;
    for f in shipped_mz_files() {
        let src = std::fs::read_to_string(&f).expect("read shipped file");
        for (round, (glue, split)) in [(0, 0), (0, 1), (1, 1)].into_iter().enumerate() {
            let variant = perturb_whitespace(&src, &mut rng, glue, split);
            if !parse("probe.mz", &variant).diagnostics.is_empty() {
                continue;
            }
            assert_fmt_properties(&format!("{} (perturbation {round})", f.display()), &variant);
            checked += 1;
        }
    }
    assert!(
        checked > 30,
        "too few perturbed variants parsed ({checked})"
    );
}

// ----------------------------------------------------------------------------
// Generated programs
// ----------------------------------------------------------------------------

/// Keywords the expression grammar accepts as identifiers.
const KW_IDENTS: &[&str] = &[
    "harmony", "bars", "meter", "gate", "tempo", "key", "form", "lyrics", "track", "bus", "part",
    "mute", "patch", "ramp", "smooth", "linear", "pickup",
];
const IDENTS: &[&str] = &[
    "x", "xs", "acc", "n", "pts", "harmony", "bars", "meter", "gate", "key",
];

fn gen_expr(rng: &mut Rng, depth: usize) -> String {
    let leaf = depth == 0 || rng.chance(25);
    if leaf {
        return match rng.below(8) {
            0 => rng
                .pick(&[
                    "1", "2", "0.5", "3beats", "440Hz", "-6dB", "25%", "1/2beats",
                ])
                .to_owned(),
            1 => rng
                .pick(&["true", "false", "\"s\"", "G3", "C#4", "Bb2"])
                .to_owned(),
            _ => rng.pick(IDENTS).to_owned(),
        };
    }
    let a = gen_expr(rng, depth - 1);
    let b = gen_expr(rng, depth - 1);
    match rng.below(16) {
        0 => format!("{a}[{b}]"),
        1 => format!("{a}[{b}][0]"),
        2 => format!("-{a}"),
        3 => format!("({a}) - {b}"),
        4 => format!("{a} + -{b}"),
        5 => format!("f({a}, {b})"),
        6 => format!("fn(i) => -{a}"),
        7 => format!("[{a}, {b}]"),
        8 => format!("{{ k: {a}, \"q\": {b} }}"),
        9 => format!("if {a} > {b} {{ {a} }} else {{ {{}} }}"),
        10 => format!("{a}.field"),
        11 => format!("{a} * {b} % 3"),
        12 => format!("[({a})..({b})]"),
        13 => format!("g(\n  {a},\n  {b}\n)"),
        14 => format!("[\n  {a},\n  {b}\n]"),
        _ => format!("{a} == {b} && !{b}"),
    }
}

fn gen_score_item(rng: &mut Rng) -> String {
    let pitch = rng.pick(&["c4", "e5", "f#5", "bb3", "^1", "^3_5", "x"]);
    let dur = rng.pick(&["", ":q", ":e.", ":h", ":q/3", ":s"]);
    let ann = rng.pick(&[
        "",
        "@mf",
        "@vel(80%)",
        "@vel(80%)@mf",
        "@bend(-2st)",
        "@palm_mute@ks(24)",
    ]);
    match rng.below(9) {
        0 => format!("r{dur}"),
        1 => format!("[c4 e4 g4]{dur}{ann}"),
        2 => format!("({pitch}{dur}{ann} d4:q)"),
        3 => format!("{pitch}{dur}( e4:q f4:q)"),
        4 => format!("e4~>f#4{dur}"),
        5 => format!("g4~{dur}"),
        6 => "#{n}".to_owned(),
        _ => format!("{pitch}{dur}{ann}"),
    }
}

fn gen_program(rng: &mut Rng) -> String {
    let mut src = String::from("piece gen\nmeter 4/4\ntempo 120bpm\nform A:4 B:4 A:4 C:2\n");
    src.push_str(
        "let n = 2\nlet x = 1\nlet xs = [1, 2, 3]\nlet pts = [[0, 1], [2, 3]]\nlet acc = 0\n",
    );
    src.push_str("fn f(a, b = 1) = a\nfn g(a, b) = b\n");
    for i in 0..(2 + rng.below(4)) {
        match rng.below(6) {
            0 => {
                let kw = rng.pick(KW_IDENTS);
                let e = gen_expr(rng, 3);
                src.push_str(&format!("fn h{i}({kw}, y = 1) =\n  {kw} + {e}\n"));
            }
            1 => {
                let e = gen_expr(rng, 3);
                src.push_str(&format!(
                    "fn {kw}(v) {{\n  let w = {e}\n  w\n}}\n",
                    kw = rng.pick(KW_IDENTS)
                ));
            }
            2 => {
                let items: Vec<String> = (0..(1 + rng.below(5)))
                    .map(|_| gen_score_item(rng))
                    .collect();
                let sec = rng.pick(&["A", "B", "A #2", "C", "B #1"]);
                src.push_str(&format!(
                    "part p{i} in {sec} : Mono {{\n  score {{\n    | {} |\n  }}\n}}\n",
                    items.join(" ")
                ));
            }
            3 => {
                let e = gen_expr(rng, 2);
                src.push_str(&format!(
                    "let r{i} = map(xs, fn(v) => {{\n  let t = {e}\n  t\n}})\n"
                ));
            }
            _ => {
                let e = gen_expr(rng, 3);
                src.push_str(&format!("let v{i} = {e}\n"));
            }
        }
    }
    src
}

#[test]
fn s_fmt_generated_programs_keep_their_meaning() {
    let mut rng = Rng(0x0123_4567_89ab_cdef);
    let mut checked = 0usize;
    for case in 0..400 {
        let program = gen_program(&mut rng);
        let variant = match case % 3 {
            0 => program.clone(),
            1 => perturb_whitespace(&program, &mut rng, 0, 0),
            _ => perturb_whitespace(&program, &mut rng, 8, 8),
        };
        let diags = parse("probe.mz", &variant).diagnostics;
        if !diags.is_empty() {
            assert!(
                case % 3 == 2,
                "generated case {case} must parse: {diags:?}\n{variant}"
            );
            continue;
        }
        assert_fmt_properties(&format!("generated case {case}"), &variant);
        checked += 1;
    }
    assert!(
        checked >= 200,
        "too few generated programs parsed ({checked})"
    );
}

// ----------------------------------------------------------------------------
// Known counterexamples and layout rules
// ----------------------------------------------------------------------------

const SCORE_HEAD: &str = "piece slur\nmeter 4/4\ntempo 120bpm\nform a:1\n";

#[test]
fn s_fmt_prefix_slur_stays_a_prefix_slur() {
    let src = format!(
        "{SCORE_HEAD}part lead in a : MonoLegato {{\n  score {{\n    | e5:q (g5:q f#5:q) e5:q |\n  }}\n}}\n"
    );
    let formatted = assert_fmt_properties("prefix slur", &src);
    assert!(
        formatted.contains("| e5:q (g5:q f#5:q) e5:q |"),
        "{formatted}"
    );
}

#[test]
fn s_fmt_postfix_slur_stays_a_postfix_slur() {
    let src = format!(
        "{SCORE_HEAD}part lead in a : MonoLegato {{\n  score {{\n    | e5:q( g5:q f#5:q) e5:q |\n  }}\n}}\n"
    );
    let formatted = assert_fmt_properties("postfix slur", &src);
    assert!(
        formatted.contains("| e5:q( g5:q f#5:q) e5:q |"),
        "{formatted}"
    );
}

#[test]
fn s_fmt_note_annotation_chain_stays_glued() {
    let src = format!(
        "{SCORE_HEAD}part lead in a : Mono {{\n  score {{\n    | c4:q@vel(80%)@mf [c4 e4]:q@ks(24)@palm_mute(1) r:h |\n  }}\n}}\n"
    );
    let formatted = assert_fmt_properties("annotation chain", &src);
    assert!(
        formatted.contains("c4:q@vel(80%)@mf [c4 e4]:q@ks(24)@palm_mute(1) r:h"),
        "{formatted}"
    );
}

#[test]
fn s_fmt_section_occurrence_of_a_pitch_letter_section_is_not_glued_into_a_pitch() {
    let src = "form A:4 B:4 A:4\npart p in A #2 = score { | c4:w | }\npart q in chorus #2 = score { | c4:w | }\n";
    let formatted = assert_fmt_properties("A #2", src);
    assert!(formatted.contains("part p in A #2 ="), "{formatted}");
    assert!(formatted.contains("part q in chorus#2 ="), "{formatted}");
}

#[test]
fn s_fmt_index_expressions_stay_attached() {
    let src = "fn first(xs) = xs[0]\nfn corner(pts, n) = pts [n - 1] [0] + pts[0][1]\nlet y = [1, 2] [0]\n";
    let formatted = assert_fmt_properties("index", src);
    assert_eq!(
        formatted,
        "fn first(xs) = xs[0]\nfn corner(pts, n) = pts[n - 1][0] + pts[0][1]\nlet y = [1, 2][0]\n"
    );
}

#[test]
fn s_fmt_bar_ranges_and_lists_after_keywords_keep_their_space() {
    let src = "form verse:8 chorus:8\noverride chorus#2 / gtr [bars 7..8] {\n  score {\n    | c4:w |\n  }\n}\nmute [a, b] during (16beats, 17beats)\n";
    let formatted = assert_fmt_properties("bar range", src);
    assert!(formatted.contains("gtr [bars 7..8] {"), "{formatted}");
    assert!(formatted.contains("mute [a, b] during"), "{formatted}");
}

#[test]
fn s_fmt_keyword_named_identifiers_are_spaced_as_identifiers() {
    let src = "fn bars (count, meter = [4, 4]) = count * meter [0]\nfn uses(harmony) = bars (harmony, meter = [3, 4])\nlet m = harmony [1]\n";
    let formatted = assert_fmt_properties("keyword idents", src);
    assert_eq!(
        formatted,
        "fn bars(count, meter = [4, 4]) = count * meter[0]\nfn uses(harmony) = bars(harmony, meter = [3, 4])\nlet m = harmony[1]\n"
    );
}

#[test]
fn s_fmt_unary_minus_after_any_operator_stays_attached() {
    let src = "let a = fn(p) => - p\nlet b = if x == - 1 { - 2 } else { - 3 }\nlet c = x % - 2\nlet d = x - 1\nlet e = [x - - 1, -x]\nlet g = fn(out) => out - 1\nlet h = 2 * (- x) - (- x)\n";
    let formatted = assert_fmt_properties("unary", src);
    assert_eq!(
        formatted,
        "let a = fn(p) => -p\nlet b = if x == -1 { -2 } else { -3 }\nlet c = x % -2\nlet d = x - 1\nlet e = [x - -1, -x]\nlet g = fn(out) => out - 1\nlet h = 2 * (-x) - (-x)\n"
    );
}

#[test]
fn s_fmt_empty_braces_stay_empty() {
    let src = "fn sing(p, opts = { }) = p\nlet r = if x { { a: 1 } } else { {   } }\n";
    let formatted = assert_fmt_properties("empty braces", src);
    assert_eq!(
        formatted,
        "fn sing(p, opts = {}) = p\nlet r = if x { { a: 1 } } else { {} }\n"
    );
}

#[test]
fn s_fmt_continuation_lines_are_indented() {
    let src = "\
fn eq(freq = 1kHz, q = 1.0) =
fx(\"fx.eq\", { frequency_hz: freq, q: q })

fn duck(thresh = -22dB) =
fx(\"fx.comp\", {
threshold_db: thresh,
mix: 1.0
})

fn rack2(amount = 0.25) = rack(
[[
fx(\"fx.gain\", { gain_db: 0dB }),
fx(\"fx.gain\", { gain_db: 1dB })
]],
mods = [{
source: \"lfo_sine\",
depth: 1.0
}],
mix = amount
)

fn opts(
a = 1,
b = 2
) = {
a: a,
b: b
}

fn chain(p) {
p
.map_notes(fn(n) => n)
.filter_notes(fn(n) => n.pitch > 60)
}

let total = 1 +
2 +
3
let after = 4
";
    let formatted = assert_fmt_properties("continuation", src);
    let expected = "\
fn eq(freq = 1kHz, q = 1.0) =
  fx(\"fx.eq\", { frequency_hz: freq, q: q })

fn duck(thresh = -22dB) =
  fx(\"fx.comp\", {
    threshold_db: thresh,
    mix: 1.0
  })

fn rack2(amount = 0.25) = rack(
  [[
    fx(\"fx.gain\", { gain_db: 0dB }),
    fx(\"fx.gain\", { gain_db: 1dB })
  ]],
  mods = [{
    source: \"lfo_sine\",
    depth: 1.0
  }],
  mix = amount
)

fn opts(
  a = 1,
  b = 2
) = {
  a: a,
  b: b
}

fn chain(p) {
  p
    .map_notes(fn(n) => n)
    .filter_notes(fn(n) => n.pitch > 60)
}

let total = 1 +
  2 +
  3
let after = 4
";
    assert_eq!(formatted, expected);
}

#[test]
fn s_fmt_declaration_continuations_and_comments_are_indented() {
    let src = "\
track gtr = rhythm -> sampler.clean()
-> [hp(85Hz)] -> band_bus @ -4.5dB
check master: lufs(-10.5LUFS .. -8.5LUFS),
true_peak(< -1.0dBTP)
harmony verse =
| Em7 | Cmaj7 |
// second system
| G | D/F# | * 2
";
    let formatted = assert_fmt_properties("declaration continuation", src);
    let expected = "\
track gtr = rhythm -> sampler.clean()
  -> [hp(85Hz)] -> band_bus @ -4.5dB
check master: lufs(-10.5LUFS .. -8.5LUFS),
  true_peak(< -1.0dBTP)
harmony verse =
  | Em7 | Cmaj7 |
  // second system
  | G | D/F# | * 2
";
    assert_eq!(formatted, expected);
}

#[test]
fn s_fmt_braced_harmony_bars_are_indented_once() {
    let src = "harmony v = {\n| Em7 | Cmaj7 |\n    | G | D |\n}\nlet x = 1\n";
    let formatted = assert_fmt_properties("braced harmony", src);
    assert_eq!(
        formatted,
        "harmony v = {\n  | Em7 | Cmaj7 |\n  | G | D |\n}\nlet x = 1\n"
    );
}

#[test]
fn s_fmt_a_continuation_inside_a_fresh_bracket_is_indented_once() {
    let src = "\
let ys = map(xs, fn(v) =>
v * 2)
let zs = fold(xs, 0, fn(acc, v) => acc +
v)
let ws = map(xs, fn(i) =>
if i > 0 {
i
} else {
-i
}
)
let total = f(1,
2) +
3
";
    let formatted = assert_fmt_properties("fresh bracket continuation", src);
    let expected = "\
let ys = map(xs, fn(v) =>
  v * 2)
let zs = fold(xs, 0, fn(acc, v) => acc +
  v)
let ws = map(xs, fn(i) =>
  if i > 0 {
    i
  } else {
    -i
  }
)
let total = f(1,
  2) +
  3
";
    assert_eq!(formatted, expected);
}

#[test]
fn s_fmt_a_line_starting_with_a_binary_operator_is_refused_not_formatted() {
    // The parser rejects a line that starts with a binary operator (E0141), so the formatter
    // reports that error instead of choosing an indentation for it.
    let src = "let x = 1\nlet y = x\n- 2\nlet t = -4\n";
    let err = format_source("probe.mz", src).unwrap_err();
    assert!(err.iter().any(|d| d.code == "E0141"), "{err:?}");
    let ok = "let x = 1\nlet y = x -\n  2\nlet t = -4\n";
    assert_fmt_properties("trailing operator", ok);
}

#[test]
fn s_fmt_refuses_with_a_diagnostic_instead_of_emitting_a_broken_file() {
    // Syntax errors are reported, never formatted.
    let err = format_source("broken.mz", "let = 3\n").unwrap_err();
    assert!(!err.is_empty());
    assert!(
        err.iter()
            .all(|d| d.code != muz_syntax::fmt::FMT_REFUSAL_CODE)
    );
}

#[test]
fn rational_durations_and_division_stay_distinct_with_comments() {
    let source = "// Keep the fraction\nlet a=1/4beats // rational\nlet b=1 / 4beats // division\nlet c=1beats / 4 // scale\n";
    let formatted = assert_fmt_properties("beat fractions", source);
    for comment in ["Keep the fraction", "rational", "division", "scale"] {
        assert_eq!(formatted.matches(comment).count(), 1);
    }
    assert!(formatted.contains("1/4beats"));
    assert!(formatted.contains("1 / 4beats"));
}

#[test]
fn lyrics_after_a_pattern_part_round_trip() {
    let head = "part lead in chorus : Vocal(voice = \"alto\", mode = Melody) = tune.up(2)";
    let same_line = assert_fmt_properties(
        "same line",
        &format!("{head}   lyrics   \"wa- ter | ooh\"\nlet a = 1\n"),
    );
    assert_eq!(
        same_line,
        format!("{head} lyrics \"wa- ter | ooh\"\nlet a = 1\n")
    );
    let next_line = format!("{head}\n  lyrics words + \" ooh\"\nlet a = 1\n");
    assert_eq!(assert_fmt_properties("next line", &next_line), next_line);
    assert_fmt_properties(
        "multi-line literal",
        &format!("{head}\n  lyrics \"wa- ter\n    ooh\"\n"),
    );
}

#[test]
fn s_fmt_map_functions_in_a_patch_are_indented_blocks() {
    let src = "patch bank() : Fx {\n node xs = map(range( 22 ),fn(i) {\n let hz=110Hz*pow(1.25,i)\n   node x=filter.svf_bp(audio.in_l,hz)\n x*0.5\n })\nout stereo(sum( xs ),xs [ -1 ])\n}\n";
    let out = assert_fmt_properties("map in a patch", src);
    assert_eq!(
        out,
        "patch bank() : Fx {\n  node xs = map(range(22), fn(i) {\n    let hz = 110Hz * pow(1.25, i)\n    node x = filter.svf_bp(audio.in_l, hz)\n    x * 0.5\n  })\n  out stereo(sum(xs), xs[-1])\n}\n"
    );
}
