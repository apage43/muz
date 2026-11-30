# muz2 (`mz`)

`muz2` is a typed musical score, performance, synthesis, and studio collaboration system centered on `.mz` source files and the `mz` command-line and desktop toolchain.

## Core Architecture

Every `.mz` piece compiles through three explicit, lossless layers:

1. **Score (`S` — `muz-score`):** Exact `ScoreTick` (`960,000` PPQ) timeline governed by a shared `FormSpine` (`form`, `meter`, `tempo`, `harmony` with lexical polymetric/polychordal overrides), orthogonal polyphonic `VoicingId × TieFrom × SyllableSpan` events, and law-checked bidirectional `put` lenses (`Iso`, `Proj`, `Opaque`).
2. **Performance (`P` — `muz-perform`):** Continuous `SongTime` micro-timed `Gesture` streams lowered through bounded-radius performance functions while retaining full score provenance `(SemanticHash, DefId, OccurrencePath)`.
3. **Signal Graph (`G` — `muz-graph` & `muz-rt`):** Sample-accurate routing, native DSP (`muz-kernels`), hosted CLAP/VST3 instruments and effects (`muz-plugins`), four-tier frame-bounded `RenderHorizon` planning, and an allocator-free `#![no_std]` real-time executor (`muz-rt`).

## Entry Points

- `mz check` / `mz check --audio` / `mz eval` / `mz fmt` — Lossless CST parsing, static unit/type/effect/monophonic/prosody verification, acoustic BS.1770/true-peak/LTAS checks, and canonical `.mz` formatting.
- `mz render` / `mz stems` — Sub-linear checkpointed rendering and content-addressed WavPack stem caching across 40 built-in devices and hosted CLAP/VST3 plugins.
- `mz desk` — Native GPU companion (`rune` + `wgpu`) for live transport, signal-flow mixing, A/B/X blind listening, scale/chord-degree sketching, and CAS-fenced `.mz` overrides (`mz apply`).
- `mz dawproject` & `Muz2.clap` — Full-fidelity session interchange (`com.plausiblyreliable.muz2.instrument` / `com.plausiblyreliable.muz2.fx`).

Start with [docs/README.md](docs/README.md) and [docs/architecture.md](docs/architecture.md).
