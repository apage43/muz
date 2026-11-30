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

*(Clean slate for `muz2` — recent language-ergonomics upgrades resolved:)*

- **Resolved:** Per-pad `fx:`, `sends:`, arbitrary instrument/zone `source:`, deterministic cross-pad `choke_group` truncation, and `<track>.<pad>` sidechain/automation taps on `kit(...)` via compile-time lowering (with automatic fast-path retention for simple kits).
- **Resolved:** Read-only `FormSpine` reflection (`section()`, `sections()`, `at()`, `harmony()`) plus declarative `mute [targets...] during ...` blackout windows and `std/automation.mz` (`window`, `blackout`) / `std/mix.mz` (`mix.duck(key = ...)`, `mix.dyn_eq(key = ...)`).
- **Resolved:** Tempo-synced `beats` units on `fx.delay` (`time`/`time_s`) and `fx.stutter` (`slice`/`slice_s`), plus `lfo.sync(...)` and `sin`/`cos` inside `patch` blocks.
