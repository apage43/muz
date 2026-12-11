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

### Explicit A/B choice inherits an implicit first-candidate recommendation

- **Reproduction:** Create a two-candidate audition with `--candidate 'a:Take A:a.wav'` and `--candidate 'b:Take B:b.wav:recommended'`. Both persisted candidates are marked recommended.
- **Expected:** An explicit recommendation on one candidate should suppress the first-candidate default.
- **Workaround:** Put the recommended candidate first or pass an explicit `:false` flag on the first candidate. An already recorded request keeps its historical flags.

### Repeated signal formulas in lexical patches require inline duplication

- **Reproduction:** Define `fn twice(x) = x * 2.0` in a module and call it from a patch signal expression, such as `node f = twice(note.freq)`. The call fails with `E0213`.
- **Impact:** A harmonic bank that evaluates the same moving spectral envelope at each partial repeats the envelope math for every branch.
- **Workaround:** Hoist shared compile-time data, such as a normalized envelope table, and inline the remaining signal math at each node.

### Note record velocity alias differs from the language reference

The reference lists `vel` as an alias for the readable `velocity` field. In `map_notes(fn(n) => { velocity: n.vel })`, reading the alias raises `E0331`. Use `n.velocity` in the mapping callback.

### Tempo-synced patch LFO requires an untyped beat count

- **Reproduction:** A patch node using `lfo.sync(1.75beats, wave = "sine", phase = 0.23)` fails with `E0201`. The `rate_beats` name and other beat-synced device parameters suggest a typed duration.
- **Workaround:** Write `lfo.sync(1.75, wave = "sine", phase = 0.23)` for a 1.75-beat cycle. Document this parameter's unit convention or accept typed beats alongside plain counts.

### Checkpoint fallback warning is difficult to trace in a large routing graph

An exact section render and the headless desk engine check on a multi-bus score both report `W0366` with a numeric node ID and `UnsupportedByKernel`. The section is correct after rendering from the beginning. The diagnostic gives no track, bus, device name or source span to identify which processor prevents checkpoint reuse. Including that ownership information would make it possible to isolate the unsupported device during an audition.
