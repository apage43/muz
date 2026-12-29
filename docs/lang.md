# Writing `.mz` · Language reference

Save this whole example as `study.mz`. The same two-beat idea appears twice in each bar. Only the second pass changes register. Try changing the transposition, then check the range again.

```mz
piece study
meter 4/4
tempo 120bpm
form reply:1 reply:1
tail 0.25s

let motif = seq(note(C4, 1beats), note(G4, 1beats))
let line = motif.repeat(2)
part reed in reply : Poly = line
part reed in reply#2 : Poly = line.transpose(2)
track lead = reed -> synth.studio() -> master @ -12dB
check span(line) == 4beats
check lead: range(C4..A4)
```

`bmz eval study.mz 'notes(line)'` shows the written notes. `bmz eval study.mz --json` adds the performed ones. `bmz trace study.mz --node lead --section 'reply#2'` follows an attack to its source. `bmz render study.mz --section 'reply#2' -o ending.wav` includes the final decay. `bmz docs fields` lists the callable names and argument spellings used by this build.

## Files and names

- A standalone score can hold everything. For a piece directory, put the shared header and definitions in `spine.mz`; put the players in neighbouring `.mz` files. The directory loads its immediate members. Keep experiments in a subdirectory. Check a part alone to exclude unrelated broken siblings; inspect `membership.files` and `assumed_buses` before judging a mix without the other routes.
- `use "std/patterns.mz" as rhythm` exposes `rhythm.euclidean`; `use "./tools.mz"` brings that module's own declarations into scope. Import dependencies explicitly: parts inherit spine definitions, not its imports. There is no `pub`. Alias overlapping names; avoid cycles. See `bmz docs std` for lookup and overriding. `asset hit = "samples/hit.wav"` binds a path, not the audio bytes.
- Use `//` line or `/* … */` block comments. At statement level, finish an expression on its line, continue after an operator or start the next line with `.` or `->`. Parentheses help with long expressions; separate statements sharing a line with `;`. Normal strings stay on one line. `lyrics` allows a multiline string.
- In expressions, `C4` denotes pitch 60 unless bound as a name. Write `F#3` or `Gb3` for pitch 54; `Fs3` is an ordinary name. In notation write `f#3:q`. Avoid pitch-shaped binding names and reserve `let`, `fn`, `if`, `else`, `node`, `in`, `as` and `with` for syntax. Declarations like `part` and `track` are contextual.

## Values, time and units

`let` binds a value. `fn lower(p, by = 12) = p.transpose(-by)` can be called as `lower(line, by = 2)`. Functions can use a block of local bindings ending in a value. Lambdas use `fn(n) => expression`. Pass an argument once. Use `if condition { a } else { b }` and boolean conditions for `&&`, `||` and predicates, not numbers. Give deterministic choices explicit seeds (`rand(seed, ...)`, `humanize(..., seed = 7)`). `warn` reports a problem; `fail` stops evaluation.

Lists support `xs[-1]`, `[...xs, y]`, and half-open `xs[1..3]`. Map, filter, fold and sort before constructing a pattern. Read `r.key`, copy with `{ ...r, key: value }`, or use `has` and `get(r, "key", fallback)` for optional members. `null` is not zero. Do not depend on indexing past either end.

For fixed columns, `map("07x3".chars(), fn(c) => c.parse_num())` gives `[0, 7, null, 3]`. Check for `null` **before** filtering or indexing by column. `chars()` returns Unicode scalars; `split("")` also adds empty strings at both ends. `parse_num()` accepts finite numbers, not units. `num` and `int` convert numbers, not strings. Write `0.25`, not `.25`.

- A quarter note is `1beats` = 960,000 ticks. Write `1beats / 4` for a sixteenth; `1 / 4beats` divides by a duration. Seconds (`ms`, `s`), frequency (`Hz`, `kHz`), tempo (`bpm`), pitch intervals (`st`, `c`) and gain (`dB`) are different dimensions. `1s + 500ms` is `1.5s`. Use `0s`, not `0`, when adding seconds. `1 / 2Hz` is `500ms`.
- `50%` is a ratio; `10 % 3` is a remainder. Multiply a quantity by a ratio. `20c` and `0.2st` describe the same change in pitch. `gain_of(-6dB)` gives a linear gain. Converting via `float` or `int` removes a unit. Prefer explicit units, especially for control parameters.
- `curve([[0, 0], [1, 1]], interp = "smooth")` builds a curve. `.points` and `.map(fn(y, x) => ...)` retain units. `.at(x)` (also `.value(x)`) and `.integral(a, b)` return scalars in base units. On a beat axis, plain positions in the point list are beats, but plain query arguments are ticks. For example, `curve([[0beats, 1], [1beats, 1]]).integral(0beats, 1beats)` is `960000`. Consult `bmz devices inspect ID` for storage units, percentage handling and automatable controls.
- Scalar step queries hold the previous value **through** an interior knot. For `c = curve([[0, 0], [1, 2], [2, 8]], interp = "step")`, `curve_value(c, x)` at `0.999`, `1`, `1.001` reads `0`, `0`, `2`. To land exactly on a value, use a short linear transition ending there. Scheduled automation has its own event boundaries; inspect those rather than inferring a playback delay.

## Form, harmony and placement

```mz fragment
pickup 1beats
meter 4/4, turn#1: 7/8, answer#2 [bar 2]: 3/4
tempo 112bpm, turn#1: ramp(112bpm -> 96bpm)
key D minor, turn: F major
form answer:2 turn:1 answer:2
harmony answer = | Dm7 | A7/C# |
tail 2s
```

The pickup precedes bar 1 as `pickup#1`, bar 0. Without explicit form, the longest part determines the span. `sections()`, `section("answer#2")`, `at("answer#2", bar = 2, beat = 1)` and `harmony("answer#2")` expose resolved structure. A meter change applies from its bar; a tempo ramp is linear in beats, not in elapsed seconds. For sync read `timeline.bars[].beats[]`, `local_bars` and `sections[]` in `eval --json`. Never extrapolate from the first bpm. A fixed `tail` is export decay, not more bars for notation.

For unequal harmony runs, `harmony answer = | C | % | G | % | % |` gives two bars of C and three of G. `* N` repeats the whole preceding segment, not a chain of separate chord counts.

Harmony accepts triads, extensions, alterations, slash bass, `%` for the previous chord, `NC` or `-` for no chord, repeats and `#{expr}` interpolation. In a score, `^1` starts at the active chord root; request a chord degree, then fall back to the key for a missing chord member. `b^3` lowers the degree; `^5_5` chooses the octave. No active chord means no degree lookup. A local no-chord masks the conductor's chord.

For a major seventh under an eleventh or thirteenth, spell out `Cmaj11` or `Cmaj13` (`CMaj11` and `CMaj13` also work). `CM7` and `CM9` include B, but `CM11` and `CM13` use the same B-flat as `C11` and `C13`. A slash bass changes the bass, not the seventh: `^7` over `CM13/G` is still B-flat.

A part without `in` covers the whole piece. `in answer` places a pattern at every answer; `in answer#2` replaces the generic placement there. Use `[pickup = 1beats]` for an anticipation and `[spill]` or `[spill = 1beats]` for intentional overhang. Short bars pad with rests; an overfull bar shifts what follows. Explicitly check for lost attacks and boundaries.

## Notes, drums and lyrics

```mz fragment
part melody in answer : MonoLegato {
  score { | d4:q f4:e a4:e g4:h | r:q e4:q d4:h | }
  with gate(90%), humanize(time = 4ms, vel = 5%, seed = 7)
}
part kit in answer : Drums {
  drums {
    | kick: X . . . x . . . |
    | hat: x . x g x . o . | * 2
  }
}
```

- `|` delimits bars. Write scientific pitches (`f#4`, `eb3`), `[d4 f4 a4]:h` for simultaneous tones, `r:q` for a rest, `x:q` for a mute. Durations inherit: `:w :h :q :e :s :t` are 4, 2, 1, ½, ¼ and ⅛ beats. Dots extend; fractions such as `:1/3` divide a beat. `:g` is a grace attack leading into the next note, not a full beat.
- Repeat a segment with `| * 2`; use `|1` and `|2` for alternate endings. Tie a matching tone with `~`, glide with `~>`, slur with parentheses. Use `@p`, `@mf`, `@vel(80%)`, `@<` or `@>` ending at another dynamic, `@accent`, `@staccato`, `@tenuto`, `@pizz`, `@glide(40ms)`, `@cc(1, 60%)`, `@bend(1st)` and `@ks(C1)` for expression. A tie, a slur and a longer gate are not interchangeable.
- `@tenuto` multiplies the current gate by 0.98 and velocity by 1.02. On a plain 92% gate that gives 90.16%, **not** a full beat. For a full written duration use `note(C4, 1beats, gate = 100%)`; inspect `release_frame` in `bmz trace --json` to check the performed result.
- Put the tie **before** the duration (`c4~:h c4:h`) and dynamics **after** it (`e4:q@mp`). Tie only matching pitches.
- Drum lanes divide each bar into steps: `x` hit, `X` accent, `o` open, `g` ghost, `.` or `-` rest; attach e.g. `x@flam`. Give lanes the same number of bars. `Drums` is a playing mode; route to `synth.drums()` or an appropriate kit.
- A named fill after a repeat starts a new segment: `drums { | snare: ..x. | * 3 | snare: xxxx | }` gives four bars. Two rows named `snare` in the same segment play simultaneously and warn.
- `Vocal(voice = "alto_warm", mode = Melody)` selects a vocal line. Other modes are `Rap`, `Spoken`, `Choir`. Put `lyrics "..."` after the score, separate bars with `|`, split syllables with hyphens and use `~` to extend. Check placement against written bars, then inspect performed syllables and `prosody`. Keep voice prompts and takes private. See `bmz docs desk` for singer setup.

## Patterns, performance and revision

Build sequential time with `seq`, layers with `stack`, and silence with `rest`. `p.repeat(7, span = 1beats)` fits boundaries from the origin; seven individually rounded sevenths need not end together. Use `p.slice(start, end)`, `.shift(offset)`, `.transpose(semitones)`, `.gate(ratio)`, `.map_notes(fn(n) => { velocity: n.velocity * 0.8 })` or rebuild with `from_notes(notes(p), span(p))` to preserve trailing silence. A note can carry `express`, tags, metadata and control pairs. For controls moving through rests use `lane`, `cc_pattern` and timed `cc_event`, `bend_event` or `ks_event` rather than attaching everything to an attack.

If `parts` is a list of patterns, write `seq(seq(parts), ending)` or `seq([...parts, ending])`. `seq(parts, ending)` mixes a list and a pattern; it does not flatten the first argument.

Keep `Poly`, `Mono`, `MonoLegato` and `PolyLegato` distinct. `with` transforms the performed events in order: swinging then humanizing is not the reverse. `fn late(n) = { onset: n.onset + 5ms, release: n.release + 5ms }` shifts both edges in seconds without changing written beats. `bmz docs fields` separates written, performed and signal names. Use `track_performances` to choose a player's result, not the first version of a layered part.

In a performed modifier, `n.pitch == 60` and `n.pitch == C4` select the same key. A known whole MIDI key (0–127) works for comparison, not as a pitch interval. `gate` belongs to written notes. To halve a performed duration without moving its attack, return `{ release: n.onset + 0.5 * (n.release - n.onset) }`.

```mz fragment
override answer#2 / melody [bars 1..2, incoming = clip] {
  score { | d4:w | }
}
```

This replaces just the first bar. The upper bar is excluded. `incoming = ring` allows an earlier sustain to continue; `clip` cuts it at the boundary. Check for overlapping edits and realign replaced lyric material. Change the shared rule instead if every pass should change.

## Sound and routing

```mz
piece colour
meter 2/4
tempo 132bpm
form a:1
tail 0.1s
patch voice() : Instrument {
  node wave = osc.sine(note.freq)
  node shape_env = env.adsr(4ms, 80ms, 60%, 90ms)
  out stereo(wave * shape_env * note.velocity)
}
part tone : Poly { score { | c4:h | } }
track key_tone = tone -> voice() -> room @ -12dB
bus room = [fx.gain(-3dB)] -> master
automate room.gain_db: -3dB -> 0dB linear
```

`track ID = PART -> INSTRUMENT -> [INSERTS] -> BUS @ GAIN` feeds an ordered chain. Omit the list for a dry track. Use `, pan = -40%` for a leftward position. `bus master = [...]` processes the sum. A sidechain keys a processor without adding the key as another mix input. Tapping a bus with `stems` is not the same as muting all other tracks with `render --only`. Without any authored tracks, parts receive studio instruments at −3 dB; once one track is declared, route every part you intend to hear.

Give repeated devices distinct `.id("...")` values. Target `automate track.device.control in answer#2 [bars 1..3]: start -> end smooth` using actual IDs and typed control values. `linear`, `step` and `smooth` describe different transitions. Verify the scheduled boundaries in `timeline.automations`. Keep linked faders distinct from downstream audio dependencies.

`patch ... : Instrument` runs per voice. `: Fx` receives `audio.in_l` and `audio.in_r`. A lexical `node` owns signal history; a `let` or pure helper must not hide state. Pass signals into helpers. Mapped banks have independent state. Use `delay.read` as a whole node and exactly one `delay.write` for its feedback, never an instantaneous cycle. `oversample(2)` or `oversample(4)` raises the internal rate. A computed table, delay bound or fixed envelope time cannot follow automation. `bmz docs fields` lists operators and fixed ports; `bmz docs std` includes working patches.

Use `patch tone(cut: Freq = 1kHz)` for a frequency default. A helper producing a list is fixed data, not a per-sample signal. For example, `let frame = make(samples)` then `let bank = [frame]` and `node wave = wavetable(bank, note.freq)` work when `make` computes a fixed sample list. Do not build the list from a live port.

Without an override, `note.brightness` follows velocity: a soft `0.25` and loud `0.75` attack have different brightness. Append `.express({brightness: 0.5})` to both patterns for the same articulation. Pressure defaults to zero and expression to one.

Native patches receive linear `tuning` (alias `pitch`) breakpoints on `note.tuning` / `note.expr(3)` in semitones. Use `note.freq * exp2(note.tuning / 12)` to apply that lane once. `note.freq` does not include the lane. `eval --events --json` distinguishes `VoiceExpressionRamp` from sampled `VoiceExpression` steps. Compare the target **and duration** at each turn, not just the point count. A patch's own `slew` can delay the landing. Other destinations retain their own ramp capabilities.

**Reproducing an older patch performance.** Smooth pitch ramps are the default. To use the Rust engine’s sampled patch tuning steps, start BMZ with `BMZ_PATCH_TUNING=stepped` (for example, `BMZ_PATCH_TUNING=stepped bmz desk .`). Use the same setting for `eval --events`, render and apply. `BMZ_PATCH_TUNING=smooth` restores the default. This choice does not quantize other instruments’ expression lanes. `recording_identity.patch_tuning` in `eval --json` and `identity.patch_tuning` on a render receipt record the choice.

`osc.square` is bipolar. At fixed duty `d` its nominal mean is `2*d - 1`, so `node raw = osc.square(note.freq, 25%)` has mean `-0.5`. Compare `raw * envelope` with `(raw + 0.5) * envelope` to hear the effect of centering **before** shaping. Leave headroom for the larger positive peak. BMZ does not silently center the signal.

Use `sampler.sfz`, `sampler.dir` or `sampler.zones` for local media. A zone can specify a path, root or fractional `root_midi`, key and velocity limits, onset offset, gain, release and round robin. A matching key alone does not guarantee an audible region. Check dependencies before rendering, then validate coverage, tuning and attacks by ear. See `bmz docs packs` and `bmz docs check`.
