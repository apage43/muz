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

### Desk accepts MP3 comparison paths but cannot load the pair

Two aligned 48 kHz stereo MP3 files registered as candidates with `mz request` and appeared in Review. Calling the same `BounceClip::load_file` used by Compare failed for each with “no RIFF tag found”. Only WavPack gets a dedicated decoder and all other paths go to the WAV reader. This makes a pair that plays separately unusable for a synchronized audition. A useful test would register two equal-duration MP3s, verify padding and encoder delay are removed, and switch between them at one shared playhead. Until that format is supported, flag the unsupported encoding when the request is made.

### Stepped pressure in native instrument patches

A continuous piecewise pressure curve can click when a native instrument multiplies its signal by `note.pressure`. The generic patch path samples the curve in roughly 15 ms steps, with at most 64 intervals per note. On a 2.8 s note the first update can jump from 0.11 to 0.77 in one frame even with a 42 ms amplitude attack. The transient repeats at the same frame offline. A shared `slew(note.pressure, 3ms, 3ms)` on the gain and filter controls suppressed it, but adds lag and cannot recover the timing of a short breakpoint between samples. A useful regression case is a held sine with a short linear pressure rise followed by a long plateau. Check the rendered gain against the authored ramp, including across render blocks.
