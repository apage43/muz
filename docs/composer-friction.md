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

### Missing explanation for an unmatched audio baseline

After adding bars to an arrangement, a full `mz check --audio --baseline` run shows a dash for every audio delta even when the earlier run measured the same gates, target and sample rate. The stored analysis frame counts differ. Keeping the exact-scope check is useful. A single diagnostic explaining which scope fields differ would save having to inspect the JSON to distinguish a changed duration from missing telemetry. Workaround used here was to report absolute values separately and run a second comparison between two prints of equal duration.

### Following the source of each performed tone

For a pattern made by mapping a list of pitches through a helper, the part declaration is available through `part_performance` in `mz eval --json`. The corresponding performed tones carry ticks, pitch and expression. It is awkward to identify the specific argument or list element responsible for an individual tone, particularly when different calls repeat the same pitch or a later pass shifts the attacks. The workaround was to join the evaluated events to a second parse of the literal calls, resolving overlaps by pitch, time and voice. A source lookup by tone ID that can distinguish the invocation from the definition and supply the originating argument span where known would allow a client to follow generated passages without duplicating the musical logic.

### Checking coverage when an instrument uses SFZ regions

The `zone_coverage` rule correctly reports an unverified result on `sampler.sfz` tracks because it requires `sampler.zones`. An out-of-range pitch did produce a render warning. To make that a checked constraint for continuous single-layer banks, the workaround was to read the included region files and assert pitch limits by hand. The same check would miss internal holes and velocity splits. A coverage rule using the resolved SFZ region map would help.

### Comparing a plug-in cache fill with a cache hit

For an unchanged 48 kHz mix with two external insert buses, two consecutive 32-bit float prints from `mz render --no-daemon --receipt` differed. Both stems reported `render_stored` on the first pass and `hit` on the second. Subtracting the prints gave a peak near −103 dBFS and RMS near −136 dBFS. Another fresh print matched the initial print exactly, and subsequent hits matched one another exactly. This can confound a sample equality check during source refactoring. Compare like cache states and inspect the receipts before attributing a residual to a score change. An indication of whether the fill and playback paths guarantee identical samples would help.
