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

- In an eight-bar, twelve-track arrangement with a single offline CLAP synth and otherwise native instruments, `mz desk --check-engine` passed loop wrap and live input but reported W0366 on the synth. Exact playback must replay the prefix because the plugin kernel cannot restore a snapshot. Check whether a warm opaque stem can serve unchanged synth audio on repeated loop seeks while restoring the native mixer separately. No incorrect playback observed.

- W0366 also occurred on an exact 12-bar section export of a 100-bar mixed-meter arrangement with two offline CLAP effects on separate buses. After preparing missing plugin stems through the full piece, the renderer reported no snapshot support on the first effect bus and replayed from the beginning for a section starting 25 seconds in. Check bus effects as well as instrument tracks when testing prefix reuse. Export completed correctly.

- On a 24-bar arrangement with continuous native automation and sampled instruments, `mz desk --check-engine` intermittently failed at “A/B/X BouncePlayer produced silent output on NullSink” after the earlier playback checks. Observed with a 15-track native build and with a 16-track variant including an offline CLAP instrument. An unchanged retry of the latter passed. Full and section renders had nonzero audio. Check whether the fixed three 25 ms waits after the workspace swap reliably capture the first A/B/X telemetry update.
