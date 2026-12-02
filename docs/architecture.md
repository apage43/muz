# `muz2` (`mz`) Clean-Sheet Architecture Specification

`muz2` is a typed musical score, performance, synthesis, and studio collaboration toolchain built around `.mz` source files and the `mz` CLI and `mz desk` companion UI.

---

## 1. `.mz` Concrete Syntax & Spine-First Modularity

`.mz` promotes compact bar-delimited musical notation (`score { | ... | }`, `drums { | ... | }`, `harmony { ... }`) to first-class lossless CST syntax with `#{expr}` interpolation. Every note, chord bracket `[...]`, harmonic degree `^n`, tie `~>`, slur `(...)`, dynamic, and barline `|` is a typed syntax node with a stable `DefId` and `SourceSpanTable` entry.

### Spine-First Multi-File Pieces

A multi-file piece anchors its shared musical structure in `spine.mz` (or a single-file `piece.mz` header). Individual part files (`drums.mz`, `bass.mz`, `guitars.mz`, `vocals.mz`) bind automatically to that `FormSpine`, allowing `mz check bass.mz` or `mz render bass.mz` to succeed in isolation even while sibling part files have syntax or type errors.

```mz
piece centrifuge

meter 4/4, bridge#1: 7/8
tempo 124bpm, outro#1: ramp(124bpm -> 98bpm)
key   E minor
form  intro:4 verse:8 chorus:8 verse:8 chorus:8 bridge:4 chorus:8 outro:4

harmony verse  = | Em7 | Cmaj7 | G | D/F# | * 2
harmony chorus = | Cmaj7 | D6 | Em9 | Bm7 | * 2

patch glass_lead(cutoff: Freq = 1.8kHz, drive: Ratio = 25%) : Instrument {
  node lfo  = osc.sine(5.2Hz)
  node osc1 = osc.saw(note.freq * detune(+4c))
  node osc2 = osc.saw(note.freq * detune(-4c))
  node flt  = filter.svf_lp((osc1 + osc2) * 0.5, cutoff + lfo * 180Hz, q = 0.8)
  out stereo(tanh(flt * (1 + drive * 3)) * env.adsr(8ms, 180ms, 65%, 240ms))
}

part gtr_rhythm in chorus : Poly {
  score {
    | [^1 ^3 ^5 ^7]:e. [:x]:s r:e [^1 ^3 ^5]:q | * 8
  }
  with strum(down 4ms), gate(78%)
}

part lead_vox in chorus#1 : Vocal(voice = "alto_warm", mode = Melody) {
  score {
    | r:q e5:q( g5:q f#5:e e5:e) | d5:h. r:q |
  }
  lyrics "hold lied ~ ~ ~ | home"
  with vibrato(rate = 5.4Hz, depth = 32c, delay = 220ms)
}

override chorus#2 / gtr_rhythm [bars 7..9] {
  score {
    | [e4~>f#4 g4~>a4 b4~>c#5]:h@glide(38ms) [f#4 a4 c#5]:h | [g4 b4 d5]:w |
  }
}

track gtr   = gtr_rhythm -> sampler.clean_strat(voice_mode = PolyLegato)
                         -> [hp(85Hz), amp.crunch(gain = 42%)] -> band_bus @ -4.5dB
track vocal = lead_vox   -> vocal.synth()
                         -> [hp(110Hz), comp(thresh = -18dB, ratio = 3.5)] -> master @ -2.0dB
bus band_bus = [comp(thresh = -14dB, ratio = 2.0, sidechain = vocal @ -6dB)] -> master @ -1.0dB

automate gtr.amp.gain in chorus#2 [bars 1..9]: 42% -> 68% smooth

check vocal:  prosody(max_phrase = 5.5s), range(G3..F5)
check master: lufs(-10.5LUFS .. -8.5LUFS), true_peak(< -1.0dBTP), sub_mono_corr(< 150Hz, > 0.95)
```

### Static Units, Effects, & Two-Stage `patch` Semantics

1. **Dimensional Numerics:** `ScoreTick` (`CANONICAL_PPQ = 960_000`), `BarPos`, `Seconds`, `SongTime`, `Hz`, `Db`, `Ratio`, `Bpm`, and `Semitones` never coerce implicitly across dimensions. `TransportSlice` guarantees 1:1 unity between `ScoreTick` and quarter-beat positions.
2. **Lexical `node` State Identity:** Inside `patch`, stateful operators require the `node` keyword, creating an explicit lexical handle and preserving referential transparency for pure `.mz` values and helper functions.
3. **Static Effects & Bytecode Lowering:** Functions carry inferred effects (`pure`, module-header `asset`, or structural-ID-keyed `seed`) and lower to register bytecode over columnar score tables with statically bounded neighbor radius `r`.

---

## 2. Three-Layer Semantic Core (`S → P → G`)

1. **Layer `S` (`muz-score` — Symbolic Score & `FormSpine`):**
   - `FormSpine` defines global sections, meters, tempo curves, and structured `ChordSpec` maps with optional lexical `(section_id, part_id)` `LocalTonalScope` overrides for polymetric and polychordal passages sharing the master `ScoreTick` clock.
   - Score events preserve three orthogonal relationships:
     - `VoicingId`: simultaneous chord onset group (including staggered `strum` attacks) so `PolyLegato` voice allocation never steals or glides between sibling chord tones.
     - `TieFrom { prev_tone, glide }`: explicit per-tone/per-string continuation edge supporting both monophonic slurs and multi-string chord-to-chord slides.
     - `SyllableSpan`: independent prosodic span (`onset_consonants`, `nucleus_vowel`, `coda_consonants`), placing coda consonants on the final covered tone regardless of slurs or rearticulations.
2. **Layer `P` (`muz-perform` — Continuous Gesture Stream):**
   - Lowers `S` into continuous `PerformedTone` and sample-accurate `GestureEvent` streams indexed by dense `ParamIdx(u16)` and structural `DefId`s. MIDI 1.0 (`u8` velocity/CC) is strictly an edge export/legacy-plugin adapter in `muz-interchange`.
3. **Layer `G` (`muz-graph`, `muz-rt`, `muz-kernels`, `muz-plugins`):**
   - One `DeviceSpec` schema registry drives `.mz` typechecking, runtime `ParamIdx` tables, `DeviceState`, `DAWProject`, `Muz2.clap`, and `mz desk` UI controls.

---

## 3. Bidirectional Surface Lenses & Unified `Change`

- **Three Static Invertibility Grades (`put`):**
  1. `Iso`: direct CST token splice preserving formatting and comments (`GetPut` holds).
  2. `Proj`: inserts or updates a scoped `override section#k / part [bars a..b]` block (`PutGet` holds), guarded by `BoundaryPolicy` (`CrossingSustainAmbiguity`) and `ControlOwner` (`SharedOwnerConflict`). Quantized sketches write `score` overrides by default; unquantized live takes bind module-header `.mid`/`.wv` `asset` files.
  3. `Opaque`: pins an override against `SemanticHash` preconditions and flags `needs_generalize` for optional observational-equivalence-checked agentic folding.
- **Unified Collaboration Store:** `.muzdesk/{notes,requests,answers,changes}/<ulid>.toml` stores immutable ULID records. Live `mz desk` playback, offline A/B bounces, and CAS-guarded `< 5 ms` `mz apply` evaluate the exact same `ChangeRecord`.

---

## 4. `#![no_std]` Real-Time Safety & Four-Tier Sub-Linear Rendering

1. **Compile-Time Zero-Allocation Core (`muz-rt`):** `muz-rt` compiles under `#![no_std]` and `#![forbid(unsafe_code)]` without `alloc`, providing fixed-word `FadeMask<WORDS>` bitsets (256+ strips without bitshift overflow), `SnapshotBlob` flat arena checkpoints, and `PcmRingCursors` decoupling hardware callbacks by 1 period from worker threads.
2. **Line-Shift-Invariant Query DB:** Byte spans reside solely in `SourceSpanTable`, so editing comments or whitespace above a declaration never invalidates `SemanticHash` memoization.
3. **Four-Tier Frame-Bounded `RenderHorizon`:**
   - `ExactFiniteHistory { frames }`: exact window replay from `max(0, start - frames)`.
   - `ExactCheckpoint { prefix_digest, max_interval_frames }`: exact restore from flat `SnapshotBlob` checkpoints on native synths, `voice_patch` interpreter/JIT, native FX, and native SFZ.
   - `OpaqueCachedStem { input_digest }`: automatic bounded WavPack LRU stem memoization in `$XDG_CACHE_HOME/mz/stems/` for external CLAP/VST3 subgraphs (`--fresh` bypasses).
   - `ApproximateAudition { pre_roll_frames, noise_floor_db }`: explicit `--preview` mode only, never used for master exports or `mz check --audio`.
4. **Multi-Client Fenced Daemon (`muz-workspace`):** One `mz-daemon` serves `mz desk` and concurrent CLI invocations over `muz-proto`, fencing state changes with `(client_id, lease_epoch, expected_revision, op_id)` and running offline renders and plugin scans in supervised out-of-process workers.

---

## 5. Crate Topology & Ownership Boundaries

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
| `muz-cli` | Single `mz` binary (`check`, `eval`, `fmt`, `render`, `stems`, `dawproject`, `vocals`, `devices`, `desk`, `note`, `request`, `stage`, `apply`, `docs`) | In-process or daemon-attached execution |
