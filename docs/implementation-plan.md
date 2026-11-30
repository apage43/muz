# `muz2` (`mz`) Milestone & Crate Implementation Plan

## Crate Topology & Ownership Boundaries

| Crate | Layer / Responsibility | Key Contracts |
| --- | --- | --- |
| `muz-types` | Spine: dimensional units, `ScoreTick` (`960,000` PPQ), `FormSpine`, `DeviceSpec`, `RenderHorizon`, typed `GateMetric` / `FidelityIssue` | `#![no_std]` core + `alloc` schemas |
| `muz-rt` | Spine: `#![no_std]` zero-alloc `AudioKernel`, `SnapshotBlob`, `FadeMask`, 1-period `PcmRingCursors` | Zero `std`, zero `alloc`, `#![forbid(unsafe_code)]` |
| `muz-proto` | Spine: unified wire & `.muzdesk/<kind>/<ulid>.toml` schemas (`ChangeRecord`, `FencedCommand`) | Single protocol in-process & over `daemon.sock` |
| `muz-syntax` | Lossless CST, modal `score` / `drums` / `harmony` lexer, `mz fmt` | Preserves trivia; rejects legacy `.muz` idioms cleanly |
| `muz-sema` | Static unit/type/effect (`pure`, `asset`, `seed`) checker & line-shift-invariant query DB | `SourceSpanTable` separated from `SemanticHash` |
| `muz-score` | Layer `S`: spine-first part binding, `VoicingId × TieFrom × SyllableSpan`, `Iso`/`Proj`/`Opaque` `put` lenses | Isolated single-part `mz check <part>.mz` |
| `muz-perform` | Layer `P`: bounded-radius bytecode VM, continuous `PerformedTone` & `GestureEvent` lowering, polyphonic voice allocation | Enforces locality radius `r` |
| `muz-graph` | Layer `G`: topological wave routing, latency compensation, `RenderHorizon` section/stem planner | Frame-bounded causal horizons |
| `muz-kernels` | Native synths (`StudioSynth`, `Sampler`, 12k-region SFZ, lexical-`node` `voice_patch` + Cranelift `patch_jit`), waveguides, convolution, FX, `WavPack` | Implements `AudioKernel` + `SnapshotBlob` |
| `muz-plugins` | Dedicated `main_thread` CLAP & VST3 host, dense `ParamIdx` queues, X11/Wayland editor bridge | Zero string lookups on audio threads |
| `muz-gates` | Embedded CMUdict prosody/slur aligner, variable-speed `sample.overrun` integral, BS.1770 LUFS/LRA, 4x true-peak, LTAS, M/S, stem-null | Emits `Vec<GateMetric>` (`< 10 ms` static prosody) |
| `muz-interchange` | Single-source `DeviceState`, `DAWProject` bundle exporter, SMF loss-reporting adapter | `--strict` gates strictly on `Approximated`/`Dropped` |
| `muz-workspace` | Multi-client lease-fenced `mz-daemon`, shm ring, out-of-process render/scan workers, bounded LRU `~/.cache/mz/{stems,vocals}`, anchor `rebase` | Supervised worker crash isolation |
| `muz-clap` | `Muz2.clap` (`com.plausiblyreliable.muz2.{instrument,fx}`) | Shares `muz-kernels` + `muz-rt` directly |
| `muz-sketch` / `muz-kb` / `muzdesk` | Native `rune` + `wgpu` studio companion (`mz desk`), `FormSpine` sketch roll, virtual keyboard, A/B/X comparator | Headless `--check-render` verification |
| `muz-cli` | Single `mz` binary (`check` with `--audio`, `eval`, `fmt`, `render`, `stems`, `dawproject`, `vocals`, `desk`, `note`, `request`, `apply`, `docs`) | In-process or daemon-attached execution |

## Phased Milestones

1. **Milestone 0 (Complete):** Sample vault symlinked at `~/.local/share/mz/packs/`, workspace and frozen spine (`muz-types`, `muz-rt`, `muz-proto`) initialized.
2. **Milestone 1 (Walking Skeleton `.mz → WAV`):**
   - **Stream 1A:** `muz-syntax`, `muz-sema`, `muz-score`, and `muz-cli` (`mz check`, `mz eval`, `mz fmt`, diagnostics).
   - **Stream 1B:** `muz-rt` executor/pool, `muz-perform` bytecode VM, `muz-graph` planner, minimal `StudioSynth` + core FX in `muz-kernels`, wired to `mz render`.
   - **Gate:** End-to-end `.mz → WAV` render; 0 re-evaluations on comment edits; isolated single-part `mz check` passing beside a broken sibling part; `#![no_std]` link verification on `muz-rt`.
3. **Milestone 2 (5 Parallel Production Subsystems):**
   - **2A (`muz-kernels`):** Lexical-`node` `voice_patch` + Cranelift `patch_jit`, native 12k-region SFZ on `SnapshotBlob`, waveguides, convolution, parallel `Rack`, `WavPack`.
   - **2B (`muz-plugins` + LRU/vocal runner):** CLAP/VST3 `main_thread` host & editors, `~/.cache/mz/stems/` WavPack LRU memoizer (`--fresh` bypass), JSON-stdio GPU vocal runner.
   - **2C (`muz-gates`):** Embedded CMUdict prosody/slur aligner, continuous `sample.overrun`, BS.1770/true-peak/LTAS/M-S/stem-null gates.
   - **2D (`muz-interchange` + `muz-clap`):** `DeviceState`, `DAWProject` (`--strict`), SMF adapter, `Muz2.clap` stem-null parity.
   - **2E (`std/`, `packs/`, `skills/`, `docs/`):** Idiomatic `.mz` standard library, sample-pack schemas, core `SKILL.md`s (`mz-note`, `mz-request`, `mz-ab`, `mz-visualizer`), `mz docs` reference, and CLI table formatting.
4. **Milestone 3 (`mz-daemon` & `mz desk` Companion):**
   - **3A (`muz-workspace`):** Lease-fenced multi-client `mz-daemon`, shm telemetry ring, out-of-process render/scan workers, `.muzdesk/` ULID CAS store & `rebase`.
   - **3B (`muzdesk`, `muz-sketch`, `muz-kb`, collab CLI):** `rune` + `wgpu` UI port, signal-flow/list dock, A/B/X comparator, `FormSpine` sketch roll, `mz note/request/apply`, headless `--check-render` at `1680x980` and `1280x800`.
5. **Milestone 4 (End-to-End Qualification):** Multi-part band + vocal composition exercising spine-first parallel authoring, checkpoint/LRU section renders, `mz check --audio` delta tables, `mz desk` `Change → mz apply`, and `mz dawproject --strict` + `Muz2.clap`.
