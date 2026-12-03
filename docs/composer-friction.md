# Composer Friction Protocol & Live Log

Record language, type-system, standard-library, or engine friction encountered while composing or producing with `mz` here—even when a local workaround lets a piece proceed.

## What Belongs Here

- Musical idioms that `.mz` syntax, `FormSpine`, lenses, or `perform` rules make awkward, verbose, or brittle.
- Engine performance, caching, checkpointing, or diagnostic gaps encountered in real projects.
- Always describe composition shapes anonymously (for example, "a 20-track arrangement with polymetric 5/8 synth ostinato"). Never include personal piece titles, lyrics, commercial reference artists, or private workspace details.

## Choosing a Resolution

1. First check whether existing `.mz` primitives and `FormSpine` / `Gesture` data already express the musical intent cleanly.
2. When a primitive is genuinely missing, add the smallest orthogonal capability in the core (`S`, `P`, or `G`) and put musical policies or instrument recipes in `std/` or `packs/`.
3. Remove each resolved entry in the commit that fixes it alongside focused synthetic tests.

---

## Active Friction Log

- **`fx.stutter` with non-zero static `tape_stop` accumulates and replays buffered audio while `active == 0.0`:** In a 38-track rock/orchestral arrangement using `fx.stutter` on a rhythm-guitar bus for a single 2-beat transition tape-stop (`active` automated to `1.0` only during the transition, `0.0` everywhere else, with static `tape_stop: 0.85` and `mix: 1.0`), `Stutter::live()` still ran at slowed playback speed (`1 - tape_stop`) while inactive—smearing transient alignment across the track and replaying ~4 seconds of buffered guitar chugs into the silent outro tail after the final dead-stop. *Workaround:* default `mix: 0.0` and `tape_stop: 0.0` on the insert and automate both parameters on/off strictly inside the target transition window alongside `active`. *Expected behavior:* when `active == 0.0`, `fx.stutter` should pass dry audio cleanly with zero tape-stop slowdown/buffer-replay bleed.

- **Acoustic checks cannot distinguish full-master and section scopes.** In a five-track arrangement with deliberately quiet sections, the full master passed its integrated loudness floor. `mz check --section` reapplied that floor to each shorter window and exited with a failure for the quiet sections, though their true peak and sub correlation passed. *Workaround:* run `mz check --audio` for the full-master verdict and read section telemetry from `--save-baseline` output separately. *Expected behavior:* support full-only and section-specific loudness constraints while allowing peak and correlation rules to apply to both scopes.

- **A block-form part with no `in <section>` is silently limited to the first section.** `part x : Poly { score { #{full_song_pattern} } }` compiled and rendered only the first section of an 88-bar piece with no diagnostic; `part x : Poly = pattern` covers the whole timeline. *Expected behavior:* cover the whole form, or warn that notes were dropped.

- **`lyrics` accepts only a string literal.** Five vocal parts sharing one chorus text had to repeat it inline, although `score` can splice a shared `let` pattern. *Expected behavior:* `lyrics` accepts a string expression.

- **A piece-local `vocals.json` does not select the vocal backend.** Only the user config file (or `MZ_VOCAL_BACKEND`) is read for the command, so a piece-local `backends` entry and its custom worker were silently ignored and the default worker ran instead; voices in the same file were found only through `MZ_VOCAL_CONFIG`. *Workaround:* set both environment variables from a launcher script. *Expected behavior:* honor a piece-local config, or warn that it is not read.

- **The vocal cache key ignores voice settings and backend.** Changing a voice profile (seed, guidance, take count) or the worker script re-synthesized only phrases whose notes or words also changed; the rest were silently served from cache. *Workaround:* `mz vocals --fresh`. *Expected behavior:* include the resolved voice profile and backend identity in the key.

- **`B#` and `Cb` pitch spellings land in the wrong octave.** While writing a melody over a major-III dominant, `b#4` resolved to MIDI 60 (expected 72) and `cb4` to MIDI 71 (expected 59), in both `score` blocks and `note("b#4", ...)`, with no diagnostic; the pitch class wraps modulo 12 before the octave is applied. `e#` and `fb` are correct. *Workaround:* spell enharmonically (`c5`, `b3`). *Expected behavior:* apply the accidental after the octave so spellings cross the B/C boundary correctly.

- **Notes with no matching sampler zone are dropped with no diagnostic.** Writing a drum part against a multi-sampled kit whose individual mic perspectives map different subsets of keys, a three-note probe on unmapped keys passed `mz check` and rendered digital silence. *Workaround:* read the zone table and remap keys per track by hand. *Expected behavior:* `mz check` warns when a part sends pitches that no zone of its `sampler.zones` instrument covers.

- **No direct way to ring a last note past the form.** A part whose final downbeat should sustain into the spine `tail` cannot simply lengthen that note: the pattern span grows past the form length and full-form span guards fail. *Workaround:* stack a `cc_pattern` that presses the sustain pedal just after the onset so the sampler holds the note-off. *Expected behavior:* allow a note to overhang the final bar into the tail without changing the pattern span.

- **`mz fmt` degrades indexing and continuation layout in expression-heavy helpers.** In a long programmatic keyboard part, formatting rewrote `x[1]` inside lambda bodies as `x [1]` and flattened the indentation of multi-line `fn ... =` and lambda continuations (semantics unchanged). *Workaround:* keep the hand formatting. *Expected behavior:* keep index brackets attached and indent continuation lines.

- **The export tail cannot be automated.** In a multi-track arrangement whose sustained final chord should fade inside the spine `tail`, `automate` / `mute ... during window(...)` breakpoints past the form end are silently clamped to the form end, and `song.beats` inside a `patch : Fx` also stops there, so the held chord was still near full level when the file ended. *Workaround:* a last-insert `patch : Fx` that detects the clamped final beat and `slew`s its own gain down. *Expected behavior:* automation and transport position continue through the tail, or a diagnostic for breakpoints past the form.

- **Samplers silently ignore most per-note expression lanes.** In a multi-track orchestral arrangement, brass accents and section swells written as `express({ volume: ... })` passed `mz check` and had no audible effect on SFZ or zone samplers; only `expression` (level) and `tuning` did anything. `pressure` and `brightness` were also ignored. *Expected behavior:* map `volume` to level, or diagnose lanes the target instrument does not consume.

- **Experimental modeled-string defects.** `std/strings.mz` articulation helpers set a `keyswitch` field that note records do not read (the field is `ks`), so spiccato, marcato and pizzicato render as sustain; keyswitch and expression lanes persist into later notes that do not set them; a slurred glide settled on the second harmonic; solo and section violins sounded an octave high above about MIDI 88, and at some bow pressures below 0.75 from about MIDI 79.

- **A sampled keyswitch program rendered silence.** A solo-string `KS` SFZ program driven with per-note `ks` values in its declared switch range produced no signal and no diagnostic, while the individual articulation programs it includes play normally.

- **Stem export is all-or-nothing and very large.** Balancing a 40-track, 3.5-minute arrangement needed section levels per bus. `mz stems --buses` always writes every track and bus twice (float WAV plus WavPack, about 9 GB) and takes as long as a full render; there is no way to select targets, sections or a format, and no built-in per-lane level report. *Workaround:* delete the WavPack copies and measure each file externally. *Expected behavior:* `--only`, `--section` and `--format` options, or a per-bus, per-section loudness table from `mz check --audio`.

- **Out-of-range array indexing is silent.** After a theme was rewritten, an articulation helper took `filter(events, ...)[0]` on an empty result; the file still passed `mz check` and the helper went on to emit notes derived from nothing. A bare `filter([1, 2], fn(x) => x > 5)[0]` evaluates without a diagnostic. *Expected behavior:* an out-of-range index (and field access on the resulting null) is a compile error naming the source span.

- **A misspelled or undefined curve function in `automate` is silent.** `automate t.g.gain_db = no_such_function([[0, 0.0], [4, -12.0]])` passed `mz check`, registered no automation and rendered without any diagnostic; it surfaced only because a re-measured stem was identical. *Expected behavior:* unknown function names in an `automate` right-hand side are a compile error.

- **A piece without a `form` is silently cut to a few bars.** In a scratch tone bench with two 16-bar parts and no `form` line, `mz check` passed and `mz render` produced a 4-bar file; the second part, which starts later, was silently absent and its stem measured as near silence. *Workaround:* declare `form a:<bars>`. *Expected behavior:* derive the length from the longest part, or warn that notes fall past the end.

- **`vocals.sing` hides a syllable/note count mismatch.** A syllable list shorter than the pattern turns the remaining notes into melismas and a longer one is truncated, with no diagnostic, unlike `lyrics "..."` (`W0302`). *Expected behavior:* a way for library functions to warn, used by `sing`.
