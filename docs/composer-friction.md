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

- A standalone audition file in a subdirectory imported a parent `spine.mz` by alias and used parts bound to that spine. With no local form or tempo the audition compiled silently on the default clock. For 400 beats at 100 BPM, `mz eval` reported 200 seconds instead of 240. A sibling spine in the audition directory restored the intended timing. A diagnostic when a standalone render uses implicit timing despite importing a module with a different declared clock would help catch this before listening.

- Inspecting the first few events of a large performance with `mz eval --json … | head` panics on stdout when the downstream reader closes the pipe (OS error 32). Saving the complete JSON and then taking its head works. A quiet exit on a broken stdout pipe would allow ordinary interactive inspection.

- A two-beat cut in a delay return needed sample-exact silence. `mute [...] during window(..., floor_db = -1000dB)` compiled without a diagnostic, but the gain stage clamps at −160 dB and the float stem retained nonzero samples throughout the cut. A final stereo FX patch multiplying both channels by an automated ratio of zero cleared the stem. An explicit zero-gain plateau with the usual mute ramps, or a diagnostic for out-of-range floors, would make the result predictable.

- In a syllabic vocal part, written stress suffixes were reflected in `mz eval --json` and the prosody gate but lost in the external worker. The batched protocol sends `phonemes: null` when a lyric is present. The stock worker then strips the stress digit and looks up the word again, reversing a deliberately unstressed vowel and weakening another featured syllable. Explicit overrides in a local adapter restored the scored phones. Preserving user-specified stress through the worker boundary, or reporting the difference, would help.
