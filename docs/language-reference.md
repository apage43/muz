# `.mz` Language Reference

`.mz` is a dimension-checked, unit-enforced musical score, performance, synthesis, and routing language built on a lossless concrete syntax tree (CST). Comments (`// ...`, `/* ... */`) and formatting trivia are preserved by `mz fmt` and excluded from declaration semantic hashes (`SourceSpanTable`), so comment or whitespace edits outside patch bodies trigger zero semantic re-evaluations in a long-lived `CompileSession` (`mz-daemon` and `mz desk`).

---

## Which value am I editing?

Run `mz docs fields` for the fields and signatures accepted by this compiler.

| When | Example | What changes |
|---|---|---|
| Building a pattern | `p.map_notes(fn(n) => { velocity: n.velocity * 0.8 })` | Written notes, before placement. Use `n.at` and `n.dur` in score time. |
| Performing a part | `fn late(n) = { onset: n.onset + 5ms, release: n.release + 5ms }` in `with late` | Performed times in seconds. A modifier can change onset, release, pitch and velocity. Neighbour offsets must be bounded. |
| Compiling a patch | `env.adsr(5ms, 90ms, 50%, 200ms)` | Attack, decay and release are fixed for this instance. |
| Playing a patch | `osc.sine(note.freq) * note.velocity` | The voice reads signals during playback. Pass signal inputs to math helpers explicitly. |

Three spellings are easy to misread.

- `F1` sounds a pitch in an expression until the file binds that name. Prefer `filter_one` for a binding when you also need the pitch. In a score, write `f1:q`.
- `50%` gives the ratio 0.5. In `10 % 3` the percent sign sits between operands and gives the remainder 1.
- `xs[1..3]` selects the second and third list items. `p.slice(1beats, 3beats)` uses offsets measured from the start of a pattern. `[bars 1..3]` selects the first two bars of the section. All three stop before the upper bound.

## 1. Lexical Rules, Names, & Module Structure

### Syntax, Line Breaks, Numbers, & Strings

- **Line breaks and statement continuation:** In statement context (top level, `{ }` blocks, and `part` bodies), a line break ends an expression. Continue an expression across lines by ending the line with an operator, wrapping it in parentheses, or starting the next line with `.` or `->`. Starting a line with any other binary operator is `E0141`. Line breaks inside `(...)`, `[...]`, and `{...}` are insignificant. Writing two statements on one line inside a block requires `;` (`E0142`).
- **Numbers, scientific notation, and `%`:** Decimal literals, underscores (`1_000`), and scientific notation (`1e3`, `2.5E-4`, `1e3Hz`) are supported. `%` directly followed by an operand (`16%n`, `10%3`, `a%(b+1)`) is the modulo operator; `50%` and `68% smooth` are percentages.
- **Strings:** Ordinary string literals must close on one line (`E0130`). A string literal written directly after `lyrics` may span multiple lines.
- **Reserved words:** `let`, `fn`, `if`, `else`, `return`, `true`, `false`, `node`, `in`, `with`, and `as` cannot be used as names (`E0133`). All other keywords (`piece`, `use`, `asset`, `part`, `track`, `bus`, `meter`, `tempo`, `key`, `form`, `harmony`, `score`, `drums`, `lyrics`, `out`, `check`, `mute`, `automate`, `override`, `pickup`, `tail`, `patch`) are contextual and valid as names outside declaration headers.
- **Pitch-shaped names:** Lexing is binding-aware. An uppercase pitch-shaped word made only of identifier characters (such as `F1`, `Bb3`, `Dbb4`) may be bound as a name (`let F1 = ...`, parameter, part, or section); every occurrence of that word in the file's expressions—and in `mz eval FILE EXPR`—reads as that name, while any unbound pitch-shaped word reads as a pitch literal. Pitch spellings containing `#` (such as `F#4`, `C##4`) cannot be binding, section, or part names (`E0132`, which suggests a valid spelling such as `fs4`), though any pitch-shaped word is accepted as a record key, field name, or named argument. Uppercase pitch literals have no negative octave in expression mode (`A-1` is subtraction); `score` blocks keep `c-1`.
- **Visibility:** Every top-level declaration is visible to importers. `pub` is not part of the language (`E0371`).

### Modules, Multi-File Projects, & Imports

A piece can live in a single `.mz` file or a spine-first directory (`spine.mz` plus independent part files such as `drums.mz`, `bass.mz`, `lead.mz`).

```mz
piece polyrhythm_etude
use "std/mix.mz" as mix
use "std/perform.mz" as perf
use "packs/virtuosity_drums.mz" as vdrums

asset kit_sfz = "virtuosity-drums/assets/Programs/02-full-kit.sfz"
```

| Construct | Purpose |
| --- | --- |
| `piece <ident>` | Declares the piece identifier (required in `spine.mz` or single-file pieces). |
| `use "<path>" [as <alias>]` | Imports definitions from `std/`, `packs/`, or sibling modules (`alias.sym` or bare). |
| `asset <ident> = "<path>"` | Module-header asset binding resolved relative to the project or `$XDG_DATA_HOME/mz/packs/`. |
| `let <ident> [: <Type>] = <expr>` | Pure value binding (constants, records, arrays, patterns, curves, FX chains, devices). |
| `fn <ident>(<params>) [: <Type>] = <expr>` / `{ ... }` | Reusable function supporting default and named arguments, lambdas `fn(x) => expr`, and pure evaluation. |

- **Namespace and import rules:**
  - `spine.mz` shares its own `let`, `fn`, `patch`, and `asset` declarations with every project file in both directory and single-file compiles, without re-exporting its own imports. Redeclaring a spine name in another file is `E0367`.
  - A bare `use "m.mz"` imports only `m`'s own top-level declarations. Referencing a name supplied by two bare imports is `E0368`.
  - Parts share one project-wide namespace with `let`, `fn`, `patch`, and `asset` names (`E0367` on clash, `E0368` against a bare import).
  - Import cycles are `E0369`; dependency cycles among bindings are `E0372`.
- **Library resolution (`std/` and `packs/`):** Library imports check the toolchain first: `$MZ_STD_DIR` (also `$MZ_STD_DIR/std/<rel>`, and `$MZ_STD_DIR/<rel without std/>` when it points straight at `std/`), the running `mz` executable's ancestor directories (up to 6 levels), `$XDG_DATA_HOME/mz` (default `~/.local/share/mz`), and the embedded copy extracted to `$XDG_CACHE_HOME/mz/library/<digest>/`. The toolchain copy wins, and a different project file at the same relative path is reported as `E0370` instead of replacing it; only when no toolchain copy exists does lookup fall back to the importing file's directory, the project root and its ancestors (up to 8 levels), and the working directory and its ancestors (up to 8 levels). Any other import resolves from the importing file's directory, the project root and its ancestors, `$MZ_STD_DIR`, the executable's ancestors, the working directory and its ancestors, and `$XDG_DATA_HOME/mz`.
- **Working on one part.** A file beside `spine.mz` inherits the spine's declarations. For example, you can read `base` directly. To write `sp.base`, keep `use "./spine.mz" as sp`. W0319 flags bare imports of the implicit spine and aliases that the file never reads. To call a patch or helper in `sound.mz`, write `use "./sound.mz"` or `use "./sound.mz" as sound` and call `sound.voice()`. Both directory and single-file builds require the import. If several neighbors define the same missing name, `E0368` lists the candidates. An explicit import keeps a second copy from changing the meaning of the call.
- **Routes during a single-file check.** You can send a track to a bus declared in an unfinished sibling. The compiler assumes the bus name exists and leaves its processing out of the isolated graph. `mz eval <path>` lists the loaded sources and assumed routes. In JSON, `membership.files` gives each source's role and importers, including library modules loaded from the embedded copy.
- **Directory builds.** The directory's immediate `.mz` files are entry points. Keep experiments in a subdirectory such as `scratch/`. An explicit import can still reach a file there or in a parent directory. A standalone file declaring its own piece or form can be checked independently of a neighboring spine. A bench file without `piece`, `form`, `meter`, `tempo` or `key` takes its form from a spine it imports: `use "../spine.mz"` next to `use "../part.mz"`.
- **Imported clocks in standalone builds.** A file with no local header can adopt spine declarations from an imported module, whereas a local header (such as `piece` or `form`) keeps the build on its own clock. When the build omits `tempo` or `meter` and falls back to the implicit `120bpm` or `4/4` default while an imported module (or its neighboring `spine.mz`) declares a conflicting clock, `W0322` warns once per ignored clock provider (combining missing `tempo` and `meter` in one message). An explicit local `tempo` or `meter` suppresses the corresponding warning.
- **Expression probing (`mz eval <path> <expr>`):** Compiles `<path>` and evaluates `<expr>` in the target module's scope, with access to every binding the file sees (including lowered parts and pitch-shaped names bound by the file).

---

## 2. Expressions, Builtins, & Methods

### Evaluation Semantics

- **Names:** A bare identifier resolves only if it is bound (`let`, `fn`, parameter, `part`, `track`, `bus`, `asset`, `patch`, imported module) or names a declared routing symbol (`master`, track, bus, part, or kit pad path such as `drums.kick`). Forward references to tracks, buses, and parts declared later or in another loaded file are resolved by pre-scanning declarations. Enum-like words (`Poly`, `PolyLegato`, `Mono`, `Melody`, `up`, `down`, `linear`, `smooth`, `step`, `ring`, `clip`, `full`, `section`, `any`) are accepted only in their specific syntactic argument positions. Any other unbound identifier is `E0320` (with nearest candidates), and an unbound called name is `E0321`. Both are reported inside a `fn` even when nothing calls it.
- **Calls:** Unknown functions (`E0321`), unknown methods (`E0322`), unknown named arguments (`E0323`), duplicate arguments (`E0324`), surplus positional arguments (`E0325`), missing required arguments (`E0326`), wrong argument types (`E0327`), and non-callable values (`E0328`) are errors. Parameter and return type annotations on `fn` (`fn f(x: Freq): Freq = ...`) are checked at evaluation time (`E0350`).
- **Records:** `{ key: val, ... }` is always parsed as a record literal, including as the body of `fn f() { a: 1 }`. Numeric keys must be quoted (`E0134`). Spread syntax `{ ...a, k: v }` merges fields. Accessing a missing field (`r.k`) is `E0331`; field access on a value without fields is `E0332`.
- **Lists & indexing:** `[a, b]`, spread `[...xs, y]`, negative single indices counting from the end (`xs[-1]`), and half-open slices `xs[a..b]` requiring `0 <= a <= b <= len` and whole indices. Out-of-range indices are `E0329`; non-indexable values or fractional indices are `E0330`. `take` and `drop` remain lenient; `get(x, key, default)` and `has(x, key)` are the lenient field/index forms across records, lists, modules, curves, and patterns. `null` is a valid literal for optional arguments.
- **Conditions:** `if ... { ... } else { ... }`, `!`, `&&`, `||`, and the predicates of `filter`, `any`, `all`, `find`, and `filter_notes` require `true` or `false` (no truthy/falsy coercion).
- **Arithmetic & limits:** Division or modulo by zero (`E0334`), invalid math domains such as `sqrt` of a negative or `log` of a non-positive (`E0335`), reversed `clamp` bounds `lo > hi` (`E0336`), expression nesting depth (`E0140`), operator chains deeper than 1000 (`E0150`), and runaway recursion (`E0357`) are errors.

### Built-In Functions

| Category | Functions |
| --- | --- |
| **Collections** | `len(x)`, `range(end)` / `range(start, end[, step])` (whole plain numbers, max 65,536 elements), `map(xs, f)`, `flat_map(xs, f)`, `filter(xs, f)`, `fold(xs, init, f)`, `reduce(xs, init, f)`, `sort_by(xs, f)`, `group_by(xs, f)` (returns list of groups in first-seen key order), `index_by(xs, f)` (returns record), `flatten(xs)`, `concat(...xs)`, `zip(a, b)`, `enumerate(xs)`, `reverse(xs)`, `take(xs, n)`, `drop(xs, n)`, `slice(xs[, start, end])`, `any(xs, f)`, `all(xs, f)`, `find(xs, f)`, `sum(xs)`, `join(xs[, sep])`, `memo(x)` |
| **Records & lookup** | `merge(...recs)`, `keys(rec)`, `values(rec)`, `has(x, key)`, `get(x, key[, default])` |
| **Conversion & text** | `str(x)`, `int(x)`, `float(x)`, `num(x)`, `format(template, ...args)` |
| **Diagnostics & RNG** | `warn(msg)` (emits `W0303`), `fail(msg)` (emits `E0337`), `rand(seed, ...)` |
| **Math** | `min(a, b, ...)`, `max(a, b, ...)`, `abs(x)`, `clamp(x, lo, hi)`, `sin(x)`, `cos(x)`, `tan(x)`, `atan(x)`, `atan2(y, x)`, `tanh(x)`, `exp(x)`, `exp2(x)`, `log(x)`, `ln(x)`, `log2(x)`, `sqrt(x)`, `pow(base, exp)`, `floor(x)`, `ceil(x)`, `round(x)`, `mod(a, b)` |
| **Pitch & gain** | `midi_to_hz(p)`, `hz_to_midi(hz)`, `db_to_lin(db)` / `gain_of(db)`, `lin_to_db(g)` / `db_of(g)`, `detune(interval)`, `pitch_to_midi(p)`, `midi_to_pitch(m)` |
| **Curves** | `curve(points[, interp = "linear"\|"smooth"\|"step"])`, `curve_value(c, x)`, `curve_integral(c, from, to)`, `curve_map(c, f)`, `curve_add(c, other)`, `curve_mul(c, other)` |
| **IRs & audio analysis** | `plate_body_ir(opts)`, `modal_ir(modes[, taps, direct])`, `minphase_ir(points[, taps])`, `audio_info(path)`, `audio_onsets(path[, threshold, min_gap_s, max_slices])` |
| **Patterns & gestures** | `note(pitch[, dur, velocity, gate, tag, articulation, express, slur])`, `rest([dur])`, `chord(pitches[, dur, velocity, gate])`, `seq(...pats)`, `stack(...pats)`, `drums(lanes[, span, voices])`, `cc_event(cc, value[, at])`, `cc_pattern(events[, span])`, `bend_event(semitones[, at])`, `ks_event(key[, at])`, `lane(name, curve)`, `span(pat)`, `notes(pat)`, `from_notes(xs[, span])`, `disjoint(a, b)`, `no_notes_in(pat, start, end)` |
| **Timeline & vocals** | `section(name)`, `sections()`, `at(section[, bar, beat])`, `harmony(section[, octave])`, `window(start, end[, ramp, floor_db][, silent = false])` (`silent` named-only), `json_encode(val)`, `part_lyrics(part)` |

- `sin`, `cos`, `tan`, `atan`, `atan2`, `tanh`, `exp`, `exp2`, `log`, `ln`, `log2`, `sqrt`, `pow`, and `lin_to_db`/`db_of` take plain numbers or ratios. `midi_to_hz` takes a pitch or plain MIDI number; `hz_to_midi` takes `Hz` or plain; `db_to_lin`/`gain_of` takes `dB` or plain; `detune` takes an interval (`st`, `c`) or plain cents. `floor`, `ceil`, and `round` preserve the input dimension (rounding score time in beats).
- Pattern function forms: `gate`, `slice`, `transpose`, `repeat`, `express`, `tag`, `map_notes`, `flat_map_notes`, and `filter_notes` can also be called as free functions with the pattern as first argument.

### Methods

| Receiver | Methods |
| --- | --- |
| **Pattern** | `.gate(ratio)`, `.express(record_or_named)`, `.tag(str)`, `.transpose(semitones)`, `.repeat(n[, span = beats])`, `.slice(start[, end])`, `.shift(beats)`, `.at(beats)`, `.lane(name, curve)`, `.scale_vel(factor)`, `.vel(v)` / `.velocity(v)`, `.map_notes(fn)`, `.flat_map_notes(fn)`, `.filter_notes(fn)`, `.with(...modifiers)`, `.span()`, `.notes()` |
| **Curve** | `.value(x)`, `.at(x)`, `.integral(from, to)`, `.map(fn)` |
| **String** | `.len()`, `.contains(text)`, `.starts_with(text)`, `.ends_with(text)`, `.split([sep])`, `.replace(from, to)`, `.trim()`, `.to_lower()`, `.to_upper()` |
| **Device** | `.id(name)`, `.with(param = val, ...)` |

---

## 3. Dimensional Units & Types

Numeric literals carry physical or musical dimensions. Static analysis checks dimensional arithmetic and patch graphs (`E0201`), and compile-time evaluation enforces type annotations (`E0350`; unknown type names are `E0250`), unit conversions (`E0346`), and parameter/modifier/check domains (`E0347`).

| Dimension | Literal Suffixes | Accepted Type Names | Notes |
| --- | --- | --- | --- |
| Frequency | `Hz`, `kHz` | `Freq`, `Hz` | `1.8kHz == 1800Hz` |
| Time | `s`, `ms` | `Seconds`, `Time`, `Duration` | `250ms == 0.25s` |
| Level / Loudness | `dB`, `dBTP`, `LUFS`, `LU` | `Db`, `Gain`, `Level` | Shared decibel dimension; check rules enforce specific suffixes |
| Ratio | `%` | `Ratio`, `Percent` | `65% == 0.65` |
| Tempo | `bpm` | `Bpm`, `Tempo` | Constant tempo and tempo curves |
| Pitch interval | `st`, `c` | `Semitones`, `Cents`, `Interval` | Pitch offsets and cent detune (`+4c`, `-12st`) |
| Score time | `ticks`, `beats` | `ScoreTick`, `Ticks`, `Beats` | Exact rational time at `CANONICAL_PPQ = 960,000` ticks/quarter |
| Scalar | *(none)* | `Float`, `Int`, `Number`, `Scalar` | Dimensionless numbers |
| Other types | — | `Pitch`, `Bool`, `String`, `Signal`, `Audio`, `Stereo`, `Instrument`, `Fx`, `Device`, `Modifier`, `FxChain`, `List`, `Array`, `Record`, `Map`, `Pattern`, `Curve`, `Fn`, `Any` | Role and collection annotations |

### Dimensional Rules

- **No cross-dimension coercion (`E0201` / `E0342`):**
  - Use matching units for addition, subtraction, remainder, range endpoints, comparisons, `min`, `max`, `clamp`, and `sum`. Units in one dimension convert automatically, so `1s + 500ms == 1.5s`. Write `0s` to add zero seconds. A plain `0` has no unit. The rules also apply inside functions and when comparing lists or records.
  - A percentage represents a dimensionless ratio. Both ratios and plain numbers scale a quantity, as in `100Hz * 50% == 50Hz`. Dividing like quantities cancels their units (`1s / 500ms == 2`), as does multiplying frequency by time (`1kHz * 2s == 2000`).
  - Dividing a scalar by frequency gives a period (`1 / 2Hz == 500ms`). Dividing by seconds gives frequency (`1 / 500ms == 2Hz`). To get a frequency ratio, put units on both frequencies, as in `220Hz / 440Hz`.
  - Write a quarter beat as `1/4beats` or `1beats / 4`. Spaces around the slash in `1 / 4beats` turn it into division by a score duration, which has no scalar reciprocal.
  - Adding an interval (`st`, `c`) to a pitch or subtracting it from a pitch transposes the note. For example, `C4 + 7st` is G4. A pitch used numerically reads as its MIDI note number (`C4 == 60`, `A4 - C4 == 9`). An interval minus a pitch is invalid.
  - At an input that explicitly accepts a plain number, the input supplies its native unit. For example, `swing(60%, 0.5)` reads the grid in beats. Inside an expression use `0.5beats`. A curve can use a plain zero as its origin. A device parameter accepts plain numbers in its documented storage unit.
  - A device declares the unit of each control. For example, `fx.pitch_shift(cents = 20)`, `fx.pitch_shift(cents = 20c)` and `fx.pitch_shift(cents = 0.2st)` all raise the pitch by a fifth of a semitone. The same conversion applies to automation. In a patch, choose the parameter's unit explicitly. Naming a plain parameter `attack_ms` leaves it dimensionless.
  - `float(x)` and `int(x)` strip the dimension, returning beats for score time (`float(2beats) == 2`).
  - `str(x)` and `format(...)` preserve units and structural summaries (`1beats`, `[1beats, "a"]`, `<pattern: 4 notes over 4beats>`, `<device fx.reverb>`).
- **Pan:** `pan` (and `pan_bias` on `fx.rack` branches) on tracks, buses, rack branches, and kit pads accepts a plain number in `-1..1` or a percentage (`-100%..100%`). Wrong dimensions (`E0346`), wrong types (`E0327`), or out-of-range values (`E0347`) are errors, never clamped.

---

## 4. `FormSpine` Declarations

`FormSpine` establishes the piece-wide timeline, pickup/anacrusis, optional export tail ring-out duration, meter map (including mid-section changes), tempo map (constant, `let` bpm expression, exact linear `ramp(...)`, or `curve(...)`), key signature (piece default and per-section overrides), form, and harmonic progression:

```mz
piece form_spine_demo

pickup 1beats
tail   3.5s
meter  4/4, bridge#1: 7/8, verse#1 [bar 3]: 5/4
tempo  124bpm, outro#1: ramp(124bpm -> 98bpm)
key    E minor, bridge: G major
form   intro:4 verse:8 chorus:8 bridge:4 chorus:8 outro:4

harmony verse  = | Em7 | Cmaj7 | G | D/F# | * 2
harmony chorus = | Cmaj7 | D6 | Em9 | Bm7 | * 2
```

- **Pickup (`pickup Nbeats`):** Adds a `pickup#1` section at bar 0 before bar 1 (`E0386` for invalid duration; `E0387` if `form` also declares a section named `pickup`). Whole-form parts without `in` start in `pickup#1`; write pickup material explicitly with `part x in pickup { ... }`. Writing a full bar into a shorter pickup raises `W0301`.
- **Meter (`meter`):** Mid-section changes (`verse#1 [bar 3]: 5/4`) govern section length, harmony placement, override and automation `[bars]` windows, lyric barlines, drum bars, and `section()`/`at()` reflection. A meter change off a barline or past its section is `E0385`.
- **Tempo (`tempo`):** Accepts a bpm literal, a bpm expression (such as a `let`), `ramp(a -> b)` (an exact linear ramp in beats, equal to a two-point linear curve), or a `curve(...)`. A piece-level `tempo ramp(...)` spans the whole form once.
- **Key (`key`):** Supports per-section overrides (`key E minor, bridge: G major`). Accepted `KeyMode` names (case-insensitive): `major` (`maj`, `ionian`), `minor` (`min`, `aeolian`), `dorian`, `phrygian`, `lydian`, `mixolydian`, `locrian`.
- **Form (`form`) & occurrences:** Repeated sections are addressed as `verse#1`, `verse#2`, `chorus#2`, or `A#2` (occurrence 2 of section `A`). A piece without `form` takes its length from its longest part. Duplicate spine declarations are `E0384`.
- **Harmony (`harmony`):** Structured `ChordSpec` symbols (`E0106` / `E0382` if malformed) support triads, extended chords, parenthesized tension groups (`Xm(add9)`, `X7(b9,#11)`, `C(6/9)`, `Cm(maj7)`), `C69` (`C6/9`), slash bass (`D/F#`), `%` (repeat previous chord), `NC` or `-` (no chord—ends the active chord; a part-local harmony starting with `NC` masks the section chord), bar repeat multipliers (`* 2`), and `#{expr}` interpolation.
- **Degree notation frame:** `^n` counts from the active chord root, selecting the chord member of that interval class first and falling back to the section key's scale step above the root. Accidentals alter the result and `_o` sets the octave (`^7` over a triad is the key's seventh, never the octave). Using a degree note where no chord is active (including inside `NC`) is `E0383`.
- **Read-only `FormSpine` reflection:**
  - `section(name)` -> `{ name, id, start, end, span, bars, start_bar, end_bar, beats_per_bar, bpm }` (`start`, `end`, `span` are typed `Beats`; unknown section names fail compilation listing valid sections).
  - `sections()` -> list of section records in `form` order.
  - `at(section, bar = 1, beat = 1)` -> typed `Beats` position (`section.start + (bar - 1) * beats_per_bar + (beat - 1)`), supporting positional or named arguments. `bar` must be a whole number and `beat` must satisfy `1 <= beat < beats_per_bar + 1` (the section end `bar = bars + 1, beat = 1` is allowed); out-of-range positions are `E0345`, wrong units `E0346`, invalid values `E0347`.
  - `harmony(section, octave = 4)` -> list of `{ at, local_at, dur, symbol, root, bass, tones }` records (`null` chord fields inside `NC`).

---

## 5. `Pattern` Values, `score`, `drums`, `lyrics`, `part`, `with`, & `override`

Both `score { | ... | }` and `drums { | ... | }` use one shared score lowering and are first-class `Pattern` expressions usable inside `part` blocks or inside `let`/`fn` helpers, and spliceable via `#{expr}` (`E0375` if wrong type):

```mz
piece arp_demo
use "std/voicings.mz" as voicings
use "std/patterns.mz" as pat

key E minor
form main:2
harmony main = | Em7 | Cmaj7 |

let motif = score { | [^1 ^3 ^5 ^7]:w | }
let arp_line = pat.arpeggiate(voicings.drop2(motif), [0, 2, 1, 3], 0.5beats)
  .express({ brightness: [[0.0, 0.3], [1.0, 0.85]] })

patch bright_pluck() : Instrument {
  node tone = filter.svf_lp(osc.saw(note.freq), 600Hz + note.brightness * 3200Hz, q = 0.8)
  out stereo(tone * env.adsr(5ms, 180ms, 40%, 120ms) * note.velocity * 0.4)
}

part lead_arp in main : Poly = arp_line.repeat(2)
track lead = lead_arp -> bright_pluck() -> master @ -6dB
```

### Four bars, two ways

Play three rising notes, leave the third one hanging for two beats, then answer a little lower. On the fourth bar, land on C. The score and the generator below make the same phrase. Save this as `answer.mz`.

```mz
piece answer
use "std/arrange.mz" as arr
meter 4/4
tempo 104bpm
key C major
form call:4 call:4

let written = score {
  | c4:q e4:q g4:h | b3:q d4:q g4:h |
  | a3:q c4:q e4:h | g3:q b3:q c4:h |
}

fn line(row) = seq([
  note(row[0], 1beats), note(row[1], 1beats), note(row[2], 2beats)
])
let generated = seq(map([
  [60, 64, 67], [59, 62, 67], [57, 60, 64], [55, 59, 60]
], line))
fn shape_of(p) = map(notes(p), fn(n) => [n.at, n.pitch, n.dur])
check shape_of(written) == shape_of(generated), "the two phrases agree"

part melody in call : Mono = generated.with(gate(85%))
let reply = note(C3, 1beats, velocity = 60%)
part answers in call : Poly = arr.place([
  [2beats, reply], [6beats, reply.transpose(7st)],
  [10beats, reply.transpose(9st)], [14beats, reply]
], 16beats)

override call#2 / melody [bars 4..5] {
  score { | g3:q b3:q c4:q g4:q | }
  with gate(85%)
}

track lead = melody -> synth.studio() -> master @ -8dB
track low = answers -> synth.studio() -> master @ -12dB
check lead: range(G3..G4), monophonic(0beats)
```

Run `mz check answer.mz`. The first check compares written attacks, pitches and lengths. The last two check the performed lead for range and overlap. Change the final G to A4 and the range check will fail.

Run `mz render answer.mz -o answer.wav` and listen for the low answer each time the lead holds a note. Each pair in `arr.place` gives a beat offset and a pattern. The 16-beat minimum leaves space after the last answer. On the second pass, `call#2` replaces just bar four. Two quarter notes take the place of the final half note, so the low C now meets a fresh attack.

Continue with [From a four-bar phrase to an approved mix](desk-and-collaboration.md#from-a-four-bar-phrase-to-an-approved-mix) in `mz docs desk` to split the players into separate files, compare the low part at two levels and export your choice.

### Part Declarations, Coverage, & Voice Modes

- **Voice modes:** `Poly`, `Mono`, `MonoLegato`, `PolyLegato`, `Drums`, `Vocal(voice = "...", mode = Melody|Rap|Spoken|Choir)` (`E0108`/`E0137` if malformed; conflicting voice modes across declarations of one part are `E0366`).
- **Coverage:** A block-form `part` without `in <section>` covers the whole form (starting in `pickup#1` if declared). `part x in sec { ... }` or `part x in sec = <pattern>` places the music at the start of every occurrence of `sec`. A specific `in sec#k` declaration replaces the general `in sec` declaration for that occurrence. Two declarations of the same part at the same specificity for one section warn `W0316` (both sound).
- **Crossing section boundaries:** `part x in sec [spill] : Poly = ...` lets notes run past the end of `sec`, where degrees follow the next section's harmony. `[spill = 1beats]` limits how far (`E0365` beyond it). `[pickup = 1beats]` starts the placement that much before `sec`. Combine them as `[pickup = 1beats, spill]`.
- **Bounds & routing:** Music extending past its section, override window, or form is `E0365` when notes are lost and `W0311` when only rests are lost. Binding a part to a non-pattern value is `E0373`. A part routed to no track warns `W0312`.
- **Bar lengths:** Each bar of a `score` block should fill one bar of its host meter; a shorter bar is padded with silence and a longer one shifts later bars (`W0301`; misaligned pattern bars warn `W0317`). A single note, chord, or rest may span several whole bars. A bar containing a `#{...}` splice may span any whole number of bars. In a standalone pattern value (`let m = score { ... }`), bars matching another declared meter are not padded to the default meter.

### `score` & `drums` Notation

- **Pitches:** Scientific pitches (`c4`, `f#4`, `eb3`, `c##4`, `dbb4`) and chord degrees (`^1`, `b^3`, `#^4_5`, with the accidental before the caret). `b#` and `cb` cross the octave boundary (`b#4 == 72`, `cb4 == 59`). Pitches must lie in `c-1..g9` (MIDI `0..127`, else `E0143`).
- **Durations:** `:w` (4 beats), `:h` (2), `:q` (1), `:e` (1/2), `:s` (1/4), `:t` (1/8), numeric fractions (`:1/3`, `:3/4`), dots (`.` = `3/2`, `..` = `7/4`), and tuplet divisors (`/3`, `/5`). Zero or out-of-range counts, denominators, or degree octaves are `E0138`.
- **Grace notes:** `:g` marks a grace note or grace chord taking no bar time; it sounds at the onset of the following note or chord (a grace note leading into nothing is `E0145`, and a hairpin cannot start or end on one `E0147`).
- **Muted notes:** `x:q` or `:x` preceded by whitespace, a barline, or an opening bracket (`[ :x ]:s`). A `:x` glued to the preceding item (`c4:x`, `c4:q:x`) is `E0110`.
- **Ties, glides, & slurs:** `~` ties to the next matching note (a tie leading nowhere lets the note ring until the part's next note, or through the export tail, without extending pattern span), `~>` glides (`e4~>f#4`), and `(...)` marks slurs.
- **Repeats & endings (voltas):** Segment repeats `| ... | * N` support repeat endings glued to the opening barline: `|1`, `|2`, `|1,3`. Bars from an ending marker to the next ending marker or the end of the segment play only on the listed 1-based passes. An ending whose pass never plays is `E0146`.
- **Annotations (`@name`):** Unknown annotations are `E0377`; wrong argument types are `E0376`.
  - **Dynamics:** `@ppp`, `@pp`, `@p`, `@mp`, `@mf`, `@f`, `@ff`, `@fff`, `@vel(v)` / `@velocity(v)` (`0..1` or `%`, else `E0378`), hairpins `@<` (crescendo) and `@>` (decrescendo) interpolating to a later dynamic or `@vel(...)`.
  - **Articulations:** `@accent`, `@staccato` (`@stacc`), `@spiccato` (`@spicc`), `@tenuto`, `@marcato`, `@palm_mute` (`@pm`), `@pizz` (`@pizzicato`), `@slur`, `@legato`, `@fermata` (default 2x) / `@fermata(factor)`.
  - **Control & pitch:** `@glide(time)`, `@ks(key)` / `@keyswitch(key)`, `@cc(cc, val)`, `@bend(st)`.
- **`drums { ... }` blocks:** Lanes (`kick`/`bd`/`bass_drum`, `rim`/`sidestick`/`rimshot`, `snare`/`sd`, `clap`/`handclap`, `low_tom`/`floor_tom`/`ftom`, `hat`/`hh`/`chh`/`closed_hat`/`hihat`, `mid_tom`/`tom2`, `open_hat`/`ohh`/`open_hihat`, `high_tom`/`tom1`, `crash`/`crash1`, `ride`/`ride1`, `bell`/`ride_bell`, `splash`, `cowbell`; unknown lane is `E0379`) take step symbols `x` (hit), `X` (accent), `o`/`O` (open), `g`/`G` (ghost), `.`/`-` (rest), barlines `|`, and `* N` repeats. Individual steps accept glued dynamics (`x@pp`), `@vel(...)`/`@velocity(...)`, and `@flam`. Mismatched bar counts across lanes in a group are `E0148`; duplicate lanes warn `W0313`; uneven step divisions warn `W0314`.

### Fitting a rhythm to a span

To put seven attacks in one beat, write `c4:q/7 c4 c4 c4 c4 c4 c4` in a score or use `note(C4, 1beats).repeat(7, span = 1beats)`. Both end at tick 960,000. Each boundary rounds from the start of the run. Rests and chords count, grace notes take no time, and drum steps divide their bar or explicit span the same way. A new bar, a new denominator or a pattern splice starts a fresh run.

Ordinary `.repeat(n)` and `* n` copy the ticks you already have. A single `note(C4, 1beats / 7)` lasts 137,143 ticks, so seven literal copies last 960,001 ticks. Use literal copies for a fixed pulse and `span` when the ending must land on a particular tick.

With `span`, the count must be positive. Each copy scales its note boundaries and control points to its share of the total. The result keeps those timings across meter changes. Choose a longer span if an interval would collapse to zero ticks (`E0347`).

### Lyrics & Typed Note Fields

- **`lyrics`:** Takes any string expression (a shared `let`, concatenation, or a literal directly after `lyrics`, which may span multiple lines). Syllables are assigned to notes in order; grace notes consume no syllable. `~` or `_` extends the previous syllable across one more note; `|` advances to the next bar of the music as written. After `[pickup = ...]`, `|` follows the bars of the `score`, counted from the pickup. A pattern keeps those bars when it only joins scores (`seq`, `*`, `repeat`), stacks scores whose bars start together, or changes notes without moving them. In any other pattern, such as `seq([note(G4, 1beats), tune])` or a slice, which is a span in beats, the first `|` ends the pickup. A tied or slurred note with no syllable left continues the previous syllable. Any other count mismatch warns `W0302` (include `|` at barlines for exact bar reporting). Words outside English pronunciation spelling warn `W0315`. An `override` drops existing lyrics in its window. `part lead in chorus : Vocal(voice = "alto") = tune lyrics "..."` sets the same words on a pattern value, which keeps its own bars and pickup. Pattern-built vocals via `std/vocals.mz` `sing(...)` check syllable counts (skipping grace notes) and warn `W0303` on mismatch.
- **Written stress.** Syllable stress suffixes `0`, `1`, and `2` carry through to the external vocal worker in batch mode via the scored phones for that word and its slurs. Unmarked words remain on the worker's own G2P. Unsupported explicit stress fails with an error.
- **`take`:** An external backend sings a phrase with the same notes and words once and reuses it. To hear a repeated chorus sung anew, number it with `with { take: 2 }` in its part body, or put `take: 2` on its notes (`vocal_take(tune, 2)` in `std/vocals.mz`). A phrase uses the take of its first numbered note.
- **`depends`:** List the files that shape a voice's sound, for example `vocal.synth(depends = ["singer/alto.yaml"])` or `with { depends: [...] }`. Paths are relative to the piece. Editing one of them makes the backend sing that voice's phrases again.
- **Programmatic builders & note records:** `note(pitch, dur, velocity = ...)`, `chord(pitches, dur, ...)`, and `rest(dur)` take `pitch` as a pitch literal, plain MIDI number, or scientific pitch string (e.g. `"a4"`), `dur` in `beats` or plain beats (seconds are an error; `note` requires `dur > 0`, `rest` requires `dur >= 0`), `velocity` in `0..1`, and `gate` in `0.01..2` (`1%..200%`). `.transpose` takes semitones; `.shift`/`.at` take beats; `.gate` takes `0.01..2`; `.vel` takes `0..1`; `.scale_vel` takes `0..100`; `.repeat(n)` and `pattern * n` take whole `n` in `0..100000`; `.slice(start, end)` rejects `end < start`.
- **Note record fields (`notes(pat)`, `map_notes`, `from_notes`):**
  - Readable and writable: `at`, `dur`, `pitch`, `velocity`, `gate`, `lyric`, `style` *(typed field; not yet consumed by vocal backends)*, `prompt`, `control` (`"score"` or `"melody"`), `seed` and `take` (whole numbers `>= 0`), `tags` (list of strings), `articulation`, `glide_s`, `slur`, `tie`, `express`, `meta`, `cc`, `bend`, `ks`, `group`.
  - On input, `vel` and `glide` are accepted for `velocity` and `glide_s`. Writing `tag` appends one string to `tags`. Read back `n.velocity`, `n.glide_s` and `n.tags`. Reading a missing field raises `E0331`. Returning an unknown note field raises `E0349`.

### Performance Modifiers (`with` & `.with(...)`)

A `with` clause on a `part` or `override` applies only to the notes of that declaration, once per section occurrence, in written order. Built-in modifier names in `with` position resolve to the built-in constructors first (so bare imports never shadow them), and `up`/`down` in `strum(up 4ms)` are parsed as syntax words. Any `with` item that is not a modifier, modifier list, vocal-option record, or lowerable pure function is `E0353`. Modifier arguments are validated without silent clamping (`E0323`-`E0327`, `E0346`, `E0347`, and `E0358` in the performance layer).

| Modifier | Parameters & Ranges | Behavior |
| --- | --- | --- |
| `gate(ratio)` | `ratio`: `1%..200%` (default `92%`) | Scales note sounding duration; runs in written order and stacks multiplicatively |
| `strum([dir] [step])` | `direction`/`dir`: `up`\|`down` (default `down`); `step`/`time`: `>= 0s` (default `4ms`) | Staggers simultaneous chord tones in written order (duplicate or repeated alias is `E0324`) |
| `humanize(timing, velocity, seed)` | `timing`/`time` `>= 0s` (`8ms`), `velocity`/`vel` `0..1` (`6%`), `seed` whole `>= 0` (`1`) | Deterministic structural-ID jitter (narrowed near time 0) |
| `swing(ratio, grid)` | `ratio`/`amount` `0..1` (`60%`), `grid` `>= 1tick` (`0.5beats`) | Delays off-grid subdivisions. Named `anchor` sets where pairs are counted from: `"bar"` (default), `"section"`, or `"beat"` (from the start of the piece). Use `"section"` or `"beat"` in odd meters to keep the pairs continuous across bar lines |
| `groove(timing, velocities, grid)` | `timing`/`offsets` list of times, `velocities`/`vel` list of `0..2`, `grid` `>= 1tick` (`0.25beats`) | Step-cyclic timing and velocity template |
| `displace(offset)` / `pocket(offset)` | `offset` time (`0s`) | Shifts note onsets ahead or behind the beat |
| `rubato(amount, period)` | `amount` time (`25ms`), `period` `>= 1tick` (`8beats`) | Periodic expressive tempo ebb and flow |
| `flam(offset, velocity)` | `offset` `>= 0s` (`25ms`), `velocity`/`vel` `0..2` (`55%`) | Adds a grace strike before each note |
| `roll(subdivisions, start, end)` | `subdivisions`/`count` whole `2..64` (`4`), `start`/`end` `0..2` (`50%`, `100%`) | Subdivides notes into a ramped roll |
| `dynamics(start, end)` | `start`/`from` (or `start .. end`), `end`/`to` `0..2` (`70%`, `100%`) | Scales velocity linearly across the scope |
| `pedal(gap, level, cc = 64)` | `gap` `>= 0s` (`40ms`), `level`/`depth` `0..1` (`100%`), `cc` whole `0..127` (`64`) | Generates sustain/half-pedal CC lifts and presses |
| `releases(offset, velocity, dur)` | `offset` semitones (`0st`), `velocity`/`vel` `0..2` (`45%`), `dur`/`duration` `>= 1ms` (`80ms`) | Emits release triggers after note-offs |
| `vibrato(rate, depth, delay)` | `rate` `>= 0.01Hz` (`5.5Hz`), `depth` `>= 0c` (`25c`), `delay` `>= 0s` (`180ms`) | Adds delayed pitch-vibrato modulation |
| `slur(glide)` | `glide` `>= 0s` (`35ms`) | Applies legato glide time across slurred notes |
| `accent_bar_start(boost)` | `boost` `-1..1` (`12%`) | Boosts velocity on bar downbeats |
| `smooth_velocity(weight)` | `weight` `0..1` (`50%`) | Blends each note's velocity toward its neighbors |

- **Reusable modifier lists:** A modifier list bound with `let` (or returned from a `fn`) can be passed directly to `with` or `.with(...)` to share one feel across declarations (for example `let feel = [humanize(6ms, 5%), swing(56%)]` used as `with feel` inside a `part` block or `pat.with(feel)`).
- **User-defined modifier functions:** A pure `.mz` function passed in `with` position is lowered to the register-bytecode performance VM when its neighbor accesses are statically bounded (`E0550`-`E0555` if it exceeds step limits, reads out-of-bounds neighbors, or cannot lower).
- **`std/perform.mz`:** Provides pattern helpers (`scale_gate`, `shift_by`, `spread`, `voice_top`, `release_notes`) and `with` preset builders (`humanize_tight`, `humanize_live`, `pocket_groove`, `groove_swing`, `strum_down`, `strum_up`, `legato_feel`, `accent_meter`) wrapping the built-in modifiers.
- **Timing & polyphony guards:** A timing modifier pushing an onset before `0s` is clamped with `W0358` up to `50ms` and fails with `E0518` beyond `50ms`. Non-finite or `> 24h` performed times are `E0519`. Voice allocation keeps up to 16 LRU voices per part, or one on a `synth.woodwind` track (`W0359` if a held voice is stolen). Note and voicing IDs are derived from structure (part, section occurrence, position, override index), so editing one part does not alter another part's humanization.

### Scoped `override` & Boundary Policy

```mz fragment
override chorus#2 / gtr_rhythm [bars 7..9] {
  score { | [^1 ^3 ^5]:h. r:q | * 2 }
}

override verse#1 / lead [bars 2..4, incoming = clip] {
  score { | d4:w | e4:w | }
}
```

- `[bars a..b]` is half-open and counted within the target section's own bar table (`E0363` if reversed or out of bounds; `E0364` on overlapping overrides; `E0360`/`E0361`/`E0362` for unknown section, occurrence, or part).
- Overrides targeting `sec#k` apply on top of overrides targeting `sec`.
- **Incoming sustains policy:** `[bars a..b, incoming = ring]` (the default) lets notes held from before the window keep ringing; `[bars a..b, incoming = clip]` (or `[incoming = clip]`) clips incoming sustains at the start of the override window. Any other attribute is `E0144`.

---

## 6. Lexical-`node` Synthesis & Custom FX (`patch : Instrument` / `: Fx`)

`patch` defines polyphonic instruments (`: Instrument`) or stereo audio effects (`: Fx`, reading `audio.in_l` / `audio.in_r`) lowered to `PatchProgram` and executed bit-identically by `VoicePatchKernel` and the Cranelift `patch_jit`, with interchangeable `SnapshotBlob` checkpoints and optional `oversample(2)` / `oversample(4)` (`E0243` for other factors):

```mz
patch warm_reed(cutoff: Freq = 2.1kHz) : Instrument {
  oversample(2)
  node half_p = clamp(0.5 * recip(max(note.freq, 80Hz)), 0.0002s, 0.025s)
  node bore   = delay.read(half_p, max_s = 0.03s, interp = "allpass")
  node back   = filter.one_pole_lp(bore, cutoff) * -0.95
  node flow   = shape(note.velocity * 0.85 - back * 2.0, [[-1, -0.4], [0, 0], [0.5, 0.35], [1, 0]], adaa = true)
  delay.write(bore, back + flow, feedback = 1.0, damping = 0.0)
  out stereo(tanh(filter.one_pole_hp(bore, 300Hz)) * env.adsr(25ms, 120ms, 86%, 160ms))
}
```

### Reusing signal math

A local function can shape several partials with the same formula. Here the second harmonic gets brighter as the player's velocity approaches 1. Both oscillators keep their own state.

```mz
fn bell(x) = exp(-0.5 * x * x)

patch partials() : Instrument {
  node fundamental = osc.sine(note.freq)
  node second = osc.sine(note.freq * 2.0)
  node low = bell(note.velocity) * fundamental
  node high = bell((1.0 - note.velocity) * 3.0) * second
  out stereo((low + high) * env.adsr(5ms, 90ms, 50%, 200ms) * 0.25)
}
```

Define the helper in the patch's module with one arithmetic expression. Pass each input explicitly, in parameter order. The compiler evaluates each argument once and inlines the math. A helper can call other local helpers and pure math operators such as `exp`, `abs`, `pow` and `clamp`. Keep oscillators, filters, delays and envelopes in patch nodes. Pass their output into the helper.

The signal path rejects recursion, branching, dynamic calls, captures, defaults and named helper arguments. Expansion is limited to 16 nested calls and 4,096 expression visits per patch. Functions that build tables before playback still run in the score evaluator.

### Repeating part of a patch

`map` builds the same nodes for each element of a list: the bands of a filter bank, the modes of a struck body, the taps of a multitap delay. This vocoder shapes a carrier on the right input with the voice on the left.

```mz
patch vocoder(q: Scalar = 6, release: Time = 30ms) : Fx {
  node bands = map(range(22), fn(i) {
    let hz = 110Hz * pow(1.25, i)
    node level = slew(abs(filter.svf_bp(audio.in_l, hz, q)), 3ms, release)
    filter.svf_bp(audio.in_r, hz, q) * level
  })
  out stereo(sum(bands) * 0.1)
}
```

The function runs when the patch is compiled, once per element, and every element has its own filters, envelopes and delays. It is one expression, or a block of `let`, `node` and `delay.write` lines that ends with the element's value. The names inside it belong to one element.

- **The list** is `range(...)`, a literal such as `[1.0, 2.76, 5.4]`, a list `node` or `let` of the patch, or a module list of numbers. A `range` bound is fixed when the patch is compiled, so a patch parameter used there cannot be automated.
- **Reading it back:** a `node` or `let` can hold a list. `sum(bands)` adds its signals, `bands[0]` picks one, and `bands[-1]` picks the last. The position is a constant, which includes the `i` of a `map`. A list on its own is not a signal (`E0230`).
- **Limits:** a list holds at most 256 elements, and `map` can expand a patch to at most 8,192 instructions and visit at most 8,192 elements (`E0230`). An error in a later element names it. A computed table is shared by all elements and cannot read their names (`E0248`). A table literal can.

### Patch operators and state

- **Stateful operator placement:** Stateful operators (`osc`, `osc.*`, `noise.*`, `filter.*`, `waveguide.*`, `env.*`, `wavetable`, `shape`, `bow_junction`, `resonator`, `slew`, `hold`, `zone_reader`, `delay.read`, `delay.write`) may appear anywhere inside the right-hand side of a `node` or inside the `out` expression (including inline and nested). They are forbidden in `let` bindings and bare statements (`E0210`), except bare `delay.write(...)`. `delay.read(...)` must be the entire right-hand side of a `node` and must be written by exactly one `delay.write` (`E0238`-`E0240`).
- **Parameter ranges & compile-time slots:**
  - Patch parameter defaults and call-site values are checked against their declared type domain (`E0347`): `Ratio` `0..1`, `Freq` and `Time` `>= 0`, `Db` and untyped unbounded (the nominal knob scale is not a hard limit).
  - Compile-time operator arguments (`env.adsr` times, `detune` cents, `clip` bounds, `delay.read` `max_s`, `keys_held` gap, `note.expr` slot, `bow_junction` friction constants, `zone_reader` channel, `oversample`, `delay.write` `damping` as a `0..1` retain fraction, `q`, `duty`, etc.) are range-checked as `E0246`. A patch parameter read in a compile-time slot or computed table is a compile-time parameter; automating it is `E0244`. Computed tables may not read patch signals (`E0248`) and must evaluate to valid tables (`E0247`).
  - A patch program rejected by the engine or JIT is an error (`E0249`), never a silent fallback.
- **Context signals:** `audio.in_l` (`audio.left`), `audio.in_r` (`audio.right`), `audio.sample_rate`, `note.freq`, `note.target_freq`, `note.velocity` (also `note.vel`), `note.gate`, `note.age`, `note.brightness`, `note.pressure`, `note.expression`, `note.tuning`, `note.expr(slot)`, `song.beats`, `song.seconds`, `song.tempo`, `tempo`, `sample_rate`, `keys_held(gap = 50ms)`.
- **Stateful operators:** `osc(wave, freq, duty, fm, phase)` (`fm` is a frequency offset in Hz added to `freq`, so FM depth is written in Hz, for example `mod * note.freq * index`), `osc.sine`, `osc.saw`, `osc.square`, `osc.triangle`/`osc.tri`, `noise.white`, `wavetable(frames, freq, position, warp_mode, warp)`, `shape(src, points, adaa = true)`, `bow_junction(...)`, `resonator(input, freq, decay)`, `waveguide.string(...)`, `delay.read(...)` + `delay.write(dl, input, ...)`, `filter.svf_lp`/`svf_hp`/`svf_bp`, `filter.notch`, `filter.one_pole_lp`/`one_pole_hp`, `filter.allpass1`, `env.adsr`, `env.mseg`, `slew`, `hold`, `zone_reader(zones, channel, speed)` (plays the first zone of its own list that covers the note's key and velocity, and is silent when none does, so readers of different lists are layers).
- **Phase functions & pure math:** `lfo.sync(period = 1beats, wave = "sine"|"saw"|"square"|"triangle", phase = 0.0)`, `sin`, `cos`, `tanh`, `pi`/`PI`, `tau`/`TAU`, `min`, `max`, `clamp`, `clip`, `abs`, `recip`, `pow`, `exp`, `exp2`, `log`, `ln`, `log2`, `sqrt`, `db_to_lin`/`gain_of`, `lin_to_db`/`db_of`, `midi_to_hz`, `hz_to_midi`, `detune`.
  - A synced LFO completes one cycle per period. For example, `lfo.sync(1.75beats, wave = "sine", phase = 0.23)` takes seven sixteenths per cycle and starts 0.23 cycles in. The period takes beats or ticks, with a minimum of one tick. To translate an old rate of 0.5 cycles per beat, use `lfo.sync(2beats)`. The phase is song beats divided by the current period in beats, plus the phase offset. It follows tempo and starts at the song position on seek or loop. Changing the period can change phase immediately.

---

## 7. Routing, Automation, 43 Built-In Devices, & `check` Rules

```mz
piece mix_and_checks_demo
use "std/mix.mz" as mix

key E minor
form verse:4 bridge:4 chorus:8 outro:4

part bass_part : Mono {
  score { | e2:w | * 20 }
}
part gtr_rhythm : Poly {
  score { | [e3 b3 e4]:w | * 20 }
}
part lead_part in verse : Poly {
  score { | g4:h a4:h | * 4 }
}
part lead_part in chorus : Poly {
  score { | b4:h d5:h | * 8 }
}

let gtr_chain = [mix.hp(85Hz), amp.crunch(drive = 42%).id("amp"), mix.widen(1.25)]

bus verb_aux = [fx.reverb(mix = 100%, size = 0.7)] -> master @ -12dB
bus band_bus = [comp(threshold_db = -14dB, ratio = 2.0, sidechain = lead_trk @ -6dB)] -> master @ -1.0dB
bus master   = [mix.hp(28Hz), fx.limiter(ceiling_db = -1.0dB)]

track bass     = bass_part  -> synth.studio() -> band_bus @ -6.0dB
track lead_trk = lead_part  -> synth.studio() -> band_bus @ -5.0dB
track gtr      = gtr_rhythm -> synth.studio() -> gtr_chain
                            -> band_bus @ -4.5dB, pan = -0.35, sends = { verb_aux: -12dB }

automate gtr.amp.drive in chorus#1 [bars 1..9]: 42% -> 68% smooth
automate verb_aux.gain_db = curve([[0beats, -96], [16beats, -12], [20beats, -96]], "step")
mute [band_bus, verb_aux] during (at("chorus#1", 8, 4), at("outro", 1, 1))
mute [band_bus] during window(at("bridge", 4, 4), at("chorus#1", 1, 1), ramp = 0.08beats, floor_db = -76dB)

check bass:   monophonic(1/32beats), range(E1..E3)
check lead_trk: range(G3..F5)
check master: lufs(-14.0LUFS .. -8.5LUFS), true_peak(< -1.0dBTP), sub_mono_corr(< 150Hz, > 0.95)
check disjoint(lead_part, rest(1beats)), "lead pattern check"
```

### Routing & Topology

- **Track and bus outputs:** Every `track` and `bus` output (`-> <target>`) must name `master` or a declared `bus` (`E0320` with candidates if undeclared; `E0374` on duplicate track or bus name). Every bus named in `sends = { aux: -12dB }`, including a kit pad's `sends:`, must be declared too (`E0320`).
- **Track sources:** The first stage of a track is a part, or a pattern written in place: `track keys = stack([left, right]) -> synth.studio() -> master`. The pattern plays once from the start of the form as a part named `<track>.part`, and takes the voice mode of the parts it reads when they share one (`Poly` otherwise). A `let` that holds a pattern needs a `part` declaration to be a source (`E0362`). A stage that is not a device where an instrument or effect belongs is `E0351`.
- **Bare outputs:** `bus dry = -> master` declares a bus with an output and no inserts.
- **Master bus inserts:** Declaring `bus master = [ ... ]` installs an insert chain on the master bus.
- **Multi-pad `kit(...)` chains:** Each pad in `kit({ pad_name: { source, midi_note, gain_db, pan, choke_group, fx, sends } })` accepts any instrument source (`patch()`, `sampler.zones(...)`, `sampler.sfz(...)`, `synth.*`, or a sample path), optional per-pad `fx:` insert chains, and post-fader per-pad `sends:`. Simple patch/sample kits stay on the single-kernel `synth.kit` fast path; kits with per-pad FX, sends, non-patch sources, or `<track>.<pad>` taps compile to per-pad chains summing into `<track>.kit_sum` with cross-pad `choke_group` truncation, per-pad sidechain taps (`sidechain: drums.kick`), and per-pad automation (`drums.kick.eq.gain_db`, `drums.kick.gain_db`, `drums.snare.send.room`).
- **Shared mute windows.** `mute [target_a, target_b, ...] during (start, end)` or `during window(start, end, ramp = 0.08beats, floor_db = -76dB, silent = false)` inserts a unity mute stage ahead of each target's fader without disturbing `automate target.gain_db`. Ramps sit inside `[start, end)`. A positive `ramp` fades into and out of the cut, while `ramp = 0beats` switches abruptly at `start` and `end`. Pass `silent = true` (`silent` is named-only on the built-in `window`, and also accepted by `automation.window` in `std/automation.mz`) for an exact zero-gain plateau instead of a dB floor. `automation.blackout` builds a finite dB curve only. `floor_db` must lie in `-160dB..0dB` (even when `silent = true`), and invalid mute windows, targets, or floors report `E0308`. Touching or overlapping windows on one target merge, keeping the lower `floor_db`, `silent = true` if either window sets it, and the shorter `ramp`.

### Automation & Curve Shapes

- **Ramps:** `automate <target> [in <section> [bars a..b]]: a -> b [linear|smooth|step]`
  - `linear` (or omitted): straight line across the span.
  - `smooth`: ease-in-out (smoothstep) ramp across the span.
  - `step`: holds `a` across the span and jumps to `b` at the end.
- **Curves:** `automate <target> = curve([[pos, val], ...], "linear"|"smooth"|"step")` (interpolation mode is case-sensitive). Positions are in `beats` (or plain beats) and must be in non-decreasing time order (`E0354`). Values share one dimension (`E0342`) and are read in the target parameter's unit. Non-curve values or bad ramp endpoints are `E0338`, empty curves `E0339`, unknown sections `E0343`, and invalid bar ranges `E0344`.
- **Scope, tail, & timing:** An `automate` line without `in` covers the whole form (its `[bars a..b]` counts from bar 1 after any pickup). Automation breakpoints, mute windows, and `song.beats` continue through the export tail at the final tempo. When two `automate` lines on one parameter meet at a boundary, the later ramp wins regardless of declaration order. Scheduled automation (including `step` curves) is applied exactly at its frame; live parameter moves (desk gestures, live overrides, `Muz2.clap` host events) glide over `20ms`.
- **Shared device names:** If two devices on one track, bus, `master` or kit pad have the same name, automating that name is `E0305`. Give each a unique `.id("...")`.
- **`fx.rack` inner automation:** `automate <track>.<name>.<param>` or `<track>.<rack>.<name>.<param>` reaches devices inside an `fx.rack`. If more than one inner device shares `<name>`, the compiler reports `E0305` (give each device an explicit `.id("...")`).

### Device Constructors, Options, & External Plugins

Use `synth.studio(waveform = "formant")` for the saw with a resonant vocal band. The value is also available as waveform 4. For `synth.waveguide`, the `excitation` choices are `"burst"` (0), `"friction"` (1) and `"breath"` (2). Each begins with a noise burst. The latter two continue driving the string while the note is held.

- **Validation:** Built-in device parameters are validated against their `DeviceSpec` unit (`E0346`), range (`E0347`, never clamped), and enum values (`E0348`). Unknown devices are `E0340`, unknown parameters `E0341`, and using an FX as an instrument (or vice versa) is `E0351`. `fx("<type_id>", ...)` constructs any registered device by canonical ID.
- **Beat-synced effects.** Set the clock with the initial value of `fx.delay(time = ...)` or `fx.stutter(slice = ...)`. A beat or tick duration follows the song. Seconds and milliseconds stay fixed. A bare initial number means seconds. Use the same clock for automation as for the initial value. Despite the slot names `time_s` and `slice_s`, a beat-bound knob, saved parameter and automation lane all store beats.
  - At each output sample, `fx.delay(time = 1beats)` reads the input one beat earlier on the tempo map. A change from 120 to 60 BPM takes one beat to move the echo from 500 to 1,000 ms. The moving read head bends pitch during that beat and keeps the attack on time. A delay of `500ms` always reads half a second back. The delay buffer holds up to two seconds.
  - When `active` switches on, `fx.stutter(slice = 0.5beats)` captures the preceding half beat. That loop keeps its length while held. New tempos and slice-length automation affect the next capture. Fixed-time slices can still be resized while held.
  - A live seek or loop wrap clears effect history and restores controls at the destination. Exact offline section renders retain the preceding audio. A tail continues at the final tempo. A standalone host supplies its current tempo per block and has no score history for a backward tempo lookup.
- **`sampler.sfz`:** Takes one `.sfz` path and an optional record supporting `defines`, `source_overlays` (`overlays`), `articulations`, `default_articulation`, `max_voices`, `gain_db`, `release_s` (`release`), and `attack_ms` (`attack`). Negative `release_s`/`attack_ms` (default `-1`) preserve the SFZ program's envelope; positive values override every region's `ampeg_release`/`ampeg_attack` at load time (not automatable).
- **External CLAP/VST3 plugins (`plugin(...)` / `clap(...)` / `vst3(...)`):** Require a bundle ID string and accept only `id`, `alias`, `state`, `state_nih_json`, `offline`, `legato_notes`, `glide_mode`, `bend_range` (`{ up, down }` or number), `keyswitch_mode`, `params`, `voice_mode`, `sidechain`, and `p<u32>` CLAP parameter keys. `params` and `automate <track>.<plugin>.<ParamName_or_pID>` accept both numeric `p<u32>` IDs and human parameter names resolved against the plugin descriptor. `state_nih_json` frames UTF-8 JSON with the 8-byte little-endian `u64` length prefix required by `nih-plug` CLAP plugins. Per-note `.express({ volume, pan, expression, tuning, vibrato, brightness, pressure })` lowers to `CLAP_EVENT_NOTE_EXPRESSION`; `legato_notes: true` lowers slurred glides to overlapping legato notes. Each curve reaches the plugin as a new value every 64 frames for the whole note, however long it is, and a `tuning` curve adds to the note's pitch and to any glide. A slurred note starts with every lane at rest and takes only its own curves, as on native instruments. `volume` and `level` both go to the plugin's one volume expression, so on a note that sets both the value sent last wins. `W0351` names lanes the plugin has no input for: all of them on a CLAP plugin that takes only MIDI notes, and `pressure` on VST3. `W0372` says how many events were lost when one block held more than fit, after a render or while the desk plays; audio made from a plugin that lost events is not cached, and the desk does not freeze it.
- **Static coverage warnings (`mz check`):** `W0350` (external sample pack or plugin not installed on this machine), `W0351` (per-note expression lane ignored by the instrument; for an external plugin only when a render is prepared, because that loads the plugin), `W0352` (keyswitch selecting nothing), `W0353` (notes no sampler zone or kit pad answers), `W0357` (notes starting past the explicit tail).

### Playing a chord with one bow

A solo string player can sustain two notes on adjacent strings. Use `with strum(up 22ms)` or `with strum(down 22ms)` to roll a larger chord. On the third attack the bow leaves the first string, and on the fourth it leaves the second. The final pair keeps its written releases. This applies to staggered, untied bowed notes in a single chord. Independent lines still need a playable fingering. A section can divide the notes among players.

Combine markings for different controls on one note. For example, `g4:q@up@spiccato@sul_g` asks for an up-bow, a bouncing stroke and the G string. The player looks up that string on each instrument. Choose one stroke, direction, contact point, string constraint, harmonic, vibrato setting and mute setting per note. Two conflicting marks such as `@up@down` produce `E0558` on the string layer. The diagnostic points to the markings and names both choices.

An explicit reversal such as `@up` after a down-bow starts a new bow even inside a slur. Repeating `@down` on a continuing down-bow keeps the current bow. Use `@retake` to reset it. If the slur exceeds the available bow, the player changes direction and reports `W0355`.

### Playing solo woodwinds

`synth.woodwind` models one player at concert pitch. Choose `profile` by name or number: `"flute"` (0), `"oboe"` (1), `"clarinet"` (2), `"bass_clarinet"` (3) or `"bassoon"` (4). The constructors in [`std/woodwinds.mz`](../std/woodwinds.mz) select the same native instrument with individual tone and vibrato settings.

```mz
piece breath
use "std/woodwinds.mz" as ww
meter 4/4
tempo 96bpm
form a:1
let phrase = score { | (g4:q b4:q) a4:h | }
part line in a : MonoLegato = ww.wind_player(phrase, ww.specs.clarinet)
track reed = line -> ww.clarinet().with(vibrato_depth = 6c) -> master
automate reed.instrument.embouchure in a: 42% -> 58% smooth
```

The slur changes fingering on one breath. The separate A starts a new tongue stroke. A second note takes over the same air column, so give simultaneous lines separate tracks. Use `check line: monophonic` to catch overlaps. The device accepts `Mono` or `MonoLegato`, not a polyphonic override.

- **Breath:** Without a `pressure` lane, velocity sets the breath level. With one, velocity still shapes the attack, but `pressure` supplies the level. A value of `0` stops the air while the key is held and lets the bore decay. `breath` scales the supply; `gain_db` trims the output. For a swell use `ww.breath_swell(pattern)`; for a fade to silence use `ww.niente(pattern)`. Both shape each note separately.
- **Colour and attacks:** `brightness` moves the embouchure around the device’s `embouchure` setting. `tongue` sets attack strength, `air` controls breath noise and `keys` controls key noise. Adjust `warmth` and `formant` (`0Hz` uses the profile setting) for tone, or `cutoff` for output filtering.
- **Expression:** `.express({ pressure: [[0, 0.3], [0.6, 0.8], [1, 0]] })` joins the points with sample-by-sample ramps over the note. `volume`, `pan`, `level`, `expression`, `tuning`, `vibrato` and `brightness` support the same curves. `vibrato_depth` is in cents and `vibrato_rate` in Hz. A per-note `vibrato` lane overrides depth (`0` to `1` gives `0c` to `60c`).
- **Automation:** Set `profile` and the noise `seed` when constructing the instrument. All other device controls can be automated. Use `mz devices inspect synth.woodwind` for their ranges.

### Canonical 43 Built-In Devices

Run `mz devices list` for the full parameter table and `mz devices inspect <id>` for scales and defaults.

> **Physical-modeling readiness:** The native bowed/plucked string family (`synth.string_instrument` and its persistent string wrappers in `std/strings.mz`) is worth trying, especially for articulations that are awkward with samples—such as continuous glides, bow changes, scoped vibrato, measured tremolo, and harmonics. The native solo woodwinds, `concert_harp` in `std/strings.mz` and orchestral `synth.waveguide` / `std/physical.mz` voices remain experimental. Audition them in context and compare with sampled libraries (`packs/sonatina.mz`, `packs/vsco2.mz`). A `synth.string_instrument` player costs little CPU before the first note and once the strings have rung out completely, which takes from about 25 seconds (violin) to 4 minutes (contrabass stopped high up, standard tier) after a note, so short rests save nothing.

- **Instruments, Samplers, & Vocal (11):** `synth.studio` (aliases `synth`, `studio_synth`), `synth.drums` (`drums.kit`, `drum_synth`), `synth.waveguide` (`waveguide`), `synth.string_instrument` (`string_instrument`), `synth.woodwind` (`woodwind`), `synth.kit` (`kit(...)`), `sampler.clean_strat`, `sampler.sfz`, `sampler.dir`, `sampler.zones`, `vocal.synth` — plus hosted `plugin(...)` / `clap(...)` / `vst3(...)`.
- **Mix, Dynamics, & Routing (12):** `bus.stereo`, `fx.gain` (`gain`, `gain_linear` multiplier `0..1`, default `1`), `fx.hp` (`hp`, `filter.hp`), `fx.lp` (`lp`, `filter.lp`), `fx.bp` (`bp`, `filter.bp`), `fx.eq` (`eq`: `bell`/`low_shelf`/`high_shelf`/`notch`), `fx.dynamic_eq` (`dynamic_eq`, sidechain-capable), `fx.comp` (`comp`: downward + upward compression, `knee_db`, `mix`, sidechain-capable), `fx.limiter` (`limiter`: lookahead true-peak), `fx.gate` (`noise_gate`), `fx.transient` (`transient`), `fx.rack` (`rack(branches, mods = [...])`).
- **Time, Space, Modulation, & Color (20):** `fx.delay` (`delay`), `fx.reverb` (`reverb`), `fx.stage` (`stage` — scoring-stage acoustics insert: seating coordinates `stage_x`/`stage_y` scaled by `room_size`, virtual spot / Decca tree / outrigger mic array `spot_mix`/`tree_mix`/`outrigger_mix` with distance delays and air absorption, early reflections `early_mix`, and a late hall FDN `hall_mix`/`rt60_s`/`damping`/`width`/`gain_db`; `hall_mix = 0` keeps per-track positioning, `hall_mix = 1` feeds a shared hall), `fx.convolution` (`conv`, `convolution` — file or `plate_body_ir`/`modal_ir`/`minphase_ir`), `fx.spring` (`spring`), `fx.chorus` (`chorus`, `flanger`), `fx.allpass` (`allpass`), `fx.pitch_shift` (`pitch_shift`), `fx.freq_shift` (`freq_shift`), `fx.sympathetic` (`sympathetic`), `fx.granular` (`granular`), `fx.stereo` (`stereo`), `fx.rotary` (`rotary`), `fx.amp_crunch` (`amp`, `amp.crunch`), `fx.drive` (`drive` — `asymmetry` shifts the working point on the curve by up to one unit after `drive`, adding even harmonics; the DC it makes is blocked and quiet signal still passes), `fx.tape` (`tape`), `fx.bitcrusher` (`bitcrusher`), `fx.envelope_filter` (`envelope_filter`), `fx.morph_filter` (`morph_filter`), `fx.stutter` (`stutter`).

### `check` Rules & Boolean Assertions

- **Targets (`check <target>: ...`):** `<target>` must be a `part`, `track`, declared `bus`, or `master` (`E0419` for unknown target). Score rules require a `part` or `track` (`E0420`).
- **Comparators & bounds:** Every numeric bound honors the written comparator: `< x` / `<= x` (ceiling), `> x` / `>= x` (floor), or `a .. b` (inclusive window). Prefix comparators (`< x`, `> x`) are valid only as check-rule arguments (`E0135`). Writing a bare scalar where a bound is required is `E0415`. Bare scalars are accepted only for `prosody` `max_phrase`, `monophonic` `tolerance`, and `sub_mono_corr` `cutoff` (which also accepts `< x`). A bare number is read in the rule's own unit; wrong units are `E0414`, empty/out-of-range bounds `E0418`.
- **Score rules** (evaluated on performed tones after `with` modifiers; `monophonic` overlap is measured in performed seconds):
  - `prosody([max_phrase = 5.5s])` — maximum unbroken vocal phrase duration in seconds.
  - `range(<bound Pitch>)` — performed pitch floor, ceiling, or window.
  - `monophonic([tolerance = 0beats])` — maximum simultaneous note overlap (tolerance in beats).
  - `overrun` / `sample_overrun` — checks held notes against `sampler.zones` WAV/FLAC recording lengths only (warns on other instrument types).
  - `zone_coverage` — verifies every performed note is covered by a zone of its `sampler.zones` instrument or, when explicitly declared, by the resolved `sampler.sfz` instrument profile (including includes, options and keyswitches across key and velocity ranges as a static upper bound without dynamic gates or sample decoding). Existing `W0353` warnings are unchanged.
- **Acoustic rules** (accept `scope = full | section | any | "section" | "section#k"`, default `any`; invalid scope or unknown section is `E0421`):
  - `lufs(<bound LUFS>)`, `lra(<bound LU|dB>)`, `true_peak(<bound dBTP|dB>)`, `crest(<bound dB>)`, `ltas(lo..hi Hz, <bound dB>)`, `ms_ratio(<bound dB>)`, `sub_mono_corr(cutoff Hz | < cutoff Hz, <bound -1..1>)`, `stem_null(<bound dB>)` (compares against a reference WAV supplied via `mz check --audio --reference <target>=<file.wav>`).
- **Boolean assertions (`check <expr> [, <message_expr>]`):** `<expr>` must evaluate to a boolean (`E0422`), and the optional message may be any expression evaluating to a string (`E0423`). A false assertion fails `mz check` (exit 1) while allowing `mz eval` and `mz render` to run. Rule lowering errors use `E0410`-`E0423` (evaluation errors in assertions report the evaluator's own diagnostic code, or `E0401` as fallback).

---

## 8. Legacy Guard Diagnostics

Legacy `.muz` files and superseded constructs emit migration diagnostics:

- `E0001`: `.muz` file extension detected — migrate source files to `.mz`.
- `E0002`: Legacy `phrase("...")` or `drum_grid("...")` call detected — replace with typed `score { | ... | }` or `drums { | ... | }` blocks (does not fire if the file defines its own `phrase` or `drum_grid`).
- `E0120`: Legacy `gate <target>:` verification declaration detected — migrate to `check <target>:` (`gate` is reserved for DSP `note.gate`, note-duration `gate(...)`, and `fx.gate`).
