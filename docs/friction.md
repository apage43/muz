# Composer friction · reporting and live log

Record anything that makes an ordinary musical task brittle or hard to express, even if you found a workaround. Leave performance feedback for a particular piece with `bmz note`. Report a reusable obstacle separately: maintainers keep this log in `docs/friction.md`, the source for `bmz docs friction`.

## Reproduce without identifying a work

1. State the musical intent and shape: meter, number of players, placement or route, and what the listener needs to judge. Strip titles, names, lyrics, prompts, local paths, recordings, private presets and identifiers. Never attach the project store or raw `eval` output.
2. Reduce to a newly written synthetic bar or two using built-ins. Include the build, command, relevant units and exact window. Give expected and observed behaviour separately. For sound, specify the onset, rate, block size and measurement or listening method; do not commit generated media.
3. Explain the workaround, its cost and the acceptance test. First look for an existing idiom in `bmz docs fields` and `bmz docs std`. Put reusable musical policy in an editable module; change a primitive only if the language or engine cannot express the intent. A diagnostic or better example may suffice.
4. Before closing, reproduce the reduced case, add a focused regression where appropriate, check affected consumers and listen if the result is audible. Update the offline example or guidance and remove the resolved entry in the same change. Never promote an unverified listening claim into a pass.

## Active friction log

### A partial listening decision can be mistaken for a whole-piece review

A repeated passage can be auditioned in isolation even though its fader affects every occurrence. A section receipt identifies the section, not the other passes. Workaround: review the linked control impact first, render the other occurrences or the full staged mix, and put the exact approved scope in the response note. A useful acceptance case is a two-pass form with an extra voice only in the first pass: a reviewer hearing only the second must see the wider edit scope before publishing it.

### A populated event report can look empty

Two independent reports found `start_frame: 0, end_frame: 0` alongside scheduled notes in `bmz eval DIR --events --json`. Zero means no upper bound here, not an empty performance. Give an explicit half-open range such as `--frames 0:96000` and check `unsupported` before drawing conclusions. The report should distinguish an unlimited request, its effective extent and a bounded window containing no events. Compare the same attacks and releases with and without explicit bounds.

For overlap checks, `bmz trace` gives the **written** end in frames. Use `release_s` or the scheduled note-off for the performed release; neither measures an effect tail. At 48 kHz and 120 BPM, four beats starting at zero with half gate end at frame 96000 on paper but release at 48000. Expose both as distinctly named frame positions.

### Profiling changes the render a reviewer can use

`render --profile` bypasses checkpoint and stem reuse and disqualifies the receipt for review. A late exact excerpt can therefore replay from the beginning. Omit profiling for repeat auditions and review renders. Two reports found `reviewable: false` hard to interpret: it does not mean unplayable, and `Exact` alone does not qualify a render. Explain bypass and required history before rendering, and give every reason for ineligibility in the receipt. Compare a cold, warm and profiled render of the same eligible native passage: identical samples, different cache and review decisions.

Concurrent renders to distinct files, or a render alongside `check --audio`, can lose a cache write to `would block`. A stem can separately exceed the in-flight allowance. Even with `warnings: []`, inspect `cache.issue`, `cache.stored` and individual stem issues. Serialize writers when reuse matters. Report the skipped object, contention or size limit, and applicable budget separately from audio faults. A failed store must not change the exact audio.

One offline profile showed high processing time on physical instruments that enter late. It did not isolate the cost before the first note. Measure that interval separately from total device time. Skipping idle work is only safe if the player reaches the same state at entry and produces identical samples thereafter, including with earlier controls.

### Inspecting work during integration

These small cases worked with the installed Rust `mz` 0.2.0 but not BMZ 0.1.0. They are not comparisons of whole projects or newer builds.

- **History.** One missing helper can make `bmz changes list DIR --all --json` fail compilation (E0321). Notes and requests remain accessible; restore the definition to inspect changes. Listing should show empty and populated histories even while broken. Mark applicability unknown until the project compiles; never relax checks on apply.
- **Directory lookup.** A named part is visible, but `bmz eval DIR 'len(rows)'` can miss a `let rows` in one member (E0320). Probe that file directly for now, losing sibling context. Resolve an unambiguous name or identify its owner; if two members define it, never silently pick one.
- **Performed pitch.** A `.with` helper comparing `n.pitch != 60` gets E0342 although a written-note comparison works. Use `C4` instead. Check integral MIDI keys against equivalent pitch literals without accepting unrelated dimensions. Point to the helper expression as well as its call site.

### Proving what was heard

- **Sustaining samples.** A float WavPack zone with `one_shot: false` can play, pass inventory and have key coverage, yet leave `sample_overrun` Unverified (`SampleUnreadable`, W0350). Rust also lacked this proof. Use float WAV, or FLAC for finished integer samples. Check duration against the decoder's frame count and rate: a fitting note should pass, a genuine transposed overrun should fail, and missing or damaged audio must never pass.
- **Plug-in settings.** Expression JSON can reduce `plugin(...)` to a generic device with empty parameters. Compare the score with `bmz devices inspect ALIAS --json`. Report the alias and explicit normalized overrides without loading the plug-in or exposing private state. Distinguish requested values, resource verification and actual playback.
- **Rule coverage.** A clean `check --audio` need not run section rules. Run the full check and each relevant `--section` separately. Report rules skipped by scope separately from passed, failed and unverified rules. A track loudness rule measures a different signal from a `render --only` mix through buses.
- **One performance, many windows.** Replaying an opaque processor can change samples even with identical scheduled events. Keep the approved print and receipt. A unity sampler replay with `stem_null` can bound the residual, not prove identity. Allow loudness, spectrum, mid/side and mono checks over named windows of the receipt-matched print without performing it again.

### Finding the first bad note

`check disjoint(a, b)` and `check all(items, predicate)` can say only “assertion is false”. Inspect the two patterns with `eval --json` or filter by the negated predicate. A useful failure names the failing clause, first overlapping pair with pitches and section/bar position, or first failing element with index and source. Test one late error among many valid rows.

### Authoring traps and missing diagnostics

- **Notation.** Tie before duration (`c4~:h c4:h`), put dynamics after it (`e4:q@mp`), and write `0.25`, not `.25`. For E0110 and E0114, show the offending token, line and column alongside byte offsets and suggest the valid spelling.
- **Repeats.** For unequal harmony runs, use `%` for each continuation bar instead of chaining repeat counts (E0102). A repeated drum lane followed by a named fill can sequence correctly despite W0313; omitting the lane name can fail E0112. Write out the bars if unsure. Distinguish continuation from a true duplicate and check both bar count and hit placement.
- **Performed duration.** `gate` belongs to written notes. For E0554 in `.with`, suggest changing `release`, e.g. `n.onset + 0.5 * (n.release - n.onset)`, so a late note keeps its onset.
- **Lists.** `seq(parts)` accepts a list of patterns; `seq(parts, ending)` does not. Suggest `seq(seq(parts), ending)` at E0327. Check that the ending follows the entire list.
- **Character rows.** Splitting on `""` adds empty strings at both ends. Filter them out before indexing. `int("7")` and `num("7")` are not string parsers; use a digit lookup. Show how to iterate characters and handle invalid digits without shifting the first column.

### Patch and automation surprises

- **Dimensions and tables.** Spell out “unitless” rather than printing an empty unit. For E0202 on a frequency default, suggest `cut: Freq = 1kHz`. A helper returning a fixed sample list can get a signal-arity error (E0230). Build a bank directly with `let bank = [make(samples)]` and pass `bank` to `wavetable`. Preserve computed banks and distinguish fixed data from signal helpers in the diagnostic.
- **Implicit expression.** Without overrides, patch brightness follows velocity, pressure is zero and expression is one. Set brightness explicitly with `express` when it selects an articulation. Show defaults next to the ports and compare soft and loud notes with and without overrides.
- **Pulse bias.** A bipolar `osc.square` at fixed duty `d` has nominal mean `2*d - 1`. Narrow pulses can thump under an envelope. Subtract the bias before shaping if needed; illustrate centered and uncorrected cases without silently changing existing patches.
- **Pitch gestures.** A non-ramping destination can receive only 65 positions even on a long bend. Patch smoothing can delay the landing. Inspect scheduled points and allow for slew. Compare short and long bends with an off-grid turn; preserve authored breakpoints and distinguish actual ramps from sampled steps. The point count alone is not evidence of audible stepping.
- **Step boundaries.** `curve_value` holds the previous value at an interior step knot and changes just after it, also in Rust. Use a short linear transition ending at the knot when the exact value matters. Check before, at and after the knot separately from scheduled automation; this is not evidence of a whole-tick playback delay.
