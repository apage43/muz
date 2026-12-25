# `muz2` (`mz`) Architecture Specification

`muz2` is a typed musical score, performance, synthesis, and studio collaboration toolchain built around `.mz` source files, the `mz` CLI, and the `mz desk` companion UI.

---

## 1. `.mz` Concrete Syntax & Spine-First Modularity

`.mz` promotes compact bar-delimited musical notation (`score { | ... | }`, `drums { | ... | }`, and bar-delimited `harmony` progressions) to first-class lossless CST syntax with `#{expr}` interpolation. Declarations carry structural `DefId` identities whose byte spans live in a separate `SourceSpanTable`, while compiled voicings and tones derive their `DefId`s structurally by hashing part name, placement scope (section occurrence or override), relative onset, voicing ordinal, and tone index rather than using a global counter—so editing one part does not perturb another part's identity or seeded humanization.

### Spine-First Multi-File Pieces

A multi-file piece anchors its shared musical structure in `spine.mz` (or a single-file `piece.mz` header). Individual part files (`drums.mz`, `bass.mz`, `guitars.mz`, `vocals.mz`) bind automatically to that `FormSpine` and share `spine.mz`'s own top-level `let`, `fn`, `patch`, and `asset` declarations, allowing `mz check bass.mz` or `mz render bass.mz` to succeed in isolation even while sibling part files have syntax or type errors.

```mz
piece centrifuge

meter 4/4, bridge#1: 7/8
tempo 124bpm, outro#1: ramp(124bpm -> 98bpm)
key E minor
form intro:4 verse:8 chorus:8 verse:8 chorus:8 bridge:4 chorus:8 outro:4

harmony verse = | Em7 | Cmaj7 | G | D/F# | * 2
harmony chorus = | Cmaj7 | D6 | Em9 | Bm7 | * 2

patch glass_lead(cutoff: Freq = 1.8kHz, drive: Ratio = 25%) : Instrument {
  node lfo = osc.sine(5.2Hz)
  node osc1 = osc.saw(note.freq * detune(+4c))
  node osc2 = osc.saw(note.freq * detune(-4c))
  node flt = filter.svf_lp((osc1 + osc2) * 0.5, cutoff + lfo * 180Hz, q = 0.8)
  out stereo(tanh(flt * (1 + drive * 3)) * env.adsr(8ms, 180ms, 65%, 240ms))
}

part gtr_rhythm in chorus : Poly {
  score {
    | [^1 ^3 ^5 ^7]:e. [:x]:s r:e [^1 ^3 ^5]:q r:q. | * 8
  }
  with strum(down 4ms), gate(78%)
}

part lead_vox in chorus#1 : Vocal(voice = "alto_warm", mode = Melody) {
  score {
    | r:q e5:q( g5:q f#5:e e5:e) | d5:h. r:q |
  }
  lyrics "hold on ~ ~ | home"
  with vibrato(rate = 5.4Hz, depth = 32c, delay = 220ms)
}

override chorus#2 / gtr_rhythm [bars 7..9] {
  score {
    | [e4~>f#4 g4~>a4 b4~>c#5]:h@glide(38ms) [f#4 a4 c#5]:h | [g4 b4 d5]:w |
  }
}

track gtr = gtr_rhythm -> sampler.clean_strat(voice_mode = PolyLegato)
  -> [hp(85Hz), amp.crunch(gain = 42%)] -> band_bus @ -4.5dB
track vocal = lead_vox -> vocal.synth()
  -> [hp(110Hz), comp(thresh = -18dB, ratio = 3.5)] -> master @ -2.0dB
bus band_bus = [comp(thresh = -14dB, ratio = 2.0, sidechain = vocal @ -6dB)] -> master @ -1.0dB

automate gtr.amp.gain in chorus#2 [bars 1..9]: 42% -> 68% smooth

check vocal: prosody(max_phrase = 5.5s), range(G3..G5)
check master: lufs(-10.5LUFS .. -8.5LUFS), true_peak(< -1.0dBTP), sub_mono_corr(< 150Hz, > 0.95)
```

### Static Units, Effects, & `patch` Semantics

1. **Dimensional Numerics:** `ScoreTick` (`CANONICAL_PPQ = 960_000`), `BarPos`, `Seconds`, `SongTime`, `Hz`, `Db`, `Ratio`, `Bpm`, and `Semitones` never coerce implicitly across dimensions (cross-dimension arithmetic, comparisons, and `min`/`max`/`clamp` are errors). `TransportSlice` maps exact `ScoreTick` bounds (`start_tick`, `end_tick`) and quarter-beat positions to audio frames.
2. **Lexical `node` State Identity:** Inside `patch`, stateful operators (`osc.*`, `noise.*`, `filter.*`, `waveguide.*`, `env.*`, `wavetable`, `shape`, `bow_junction`, `resonator`, `slew`, `hold`, `zone_reader`, `delay.read`, `delay.write`) may appear anywhere in the right-hand side of a `node` binding or inside the `out` expression (each call site allocates its own lexical state slot in left-to-right post-order). `map` lowers its function once per element, so each element owns its slots. They are forbidden in `let` bindings and bare statements (`E0210`), except `delay.write(...)` as a bare statement. `delay.read(...)` must be the direct right-hand side of a `node` binding so `delay.write` can name it (`E0210`/`E0238`), and each such delay must be written once. Stateless phase functions (`sin`, `cos`, `lfo.sync`) are allowed everywhere.
3. **Static Effects & Performance Bytecode Lowering:** Declarations and functions carry inferred effects (`pure`, `asset`, `seed` in `EffectSet`). In `muz-perform`, written voicing timing, built-in `with` modifiers (including `gate` and `strum`, in written order), and pure `.mz` modifier functions lower to register bytecode (`PerformProgram`) over a columnar `ToneTable` with statically bounded neighbour radius (`MAX_RADIUS = 8`; functions that cannot lower or read unbounded neighbours report `E0552`/`E0553`).

---

## 2. Three-Layer Semantic Core (`S → P → G`)

### What a compile shares

`CompileSession` keeps the analysis and lowering caches across edits. `compiler/loading.rs` resolves imports and records the ordered text buffers, project root and partial routing assumptions in a `LoadedTarget`. Each discovery reads a path once. Syntax scans can reuse an analysis only for the exact path and source text. For changed files the query database hands the scan, including syntax errors, to analysis. Unused scans expire at the end of discovery and analysis, even on a failed load. Every disk compile resolves membership and imports again. `compiler/pipeline/analysis.rs` binds those modules into one `BoundProject`. The pipeline then evaluates the spine and parts. If the score omits `form`, it measures the parts once and repeats evaluation at the inferred length on the same inputs. Routing validates track and bus names, attaches checks and publishes the result.

A `CompiledWorkspace` shares an immutable `SourceSnapshot`, compiled parts and a `SessionTopology`. Each part carries its score, performance metadata, voices and origin. Kit pads identify the generating track, source part and pad. A preview overlays changed text and reuses equal products, including their source locations. A fresh load discovers membership changes on disk.

### Layer responsibilities

1. **Layer `S` (`muz-score` — Symbolic Score & `FormSpine`):**
   - `FormSpine` defines global sections, meters (including mid-section meter changes), tempo curves, piece and per-section keys, optional `pickup` bars, and structured `ChordSpec` maps (including `NC`/`-`), with optional lexical `(section_id, part_id)` `LocalTonalScope` overrides for polymetric and polychordal passages sharing the master `ScoreTick` clock.
   - Compiled score events (`ScoreEvent::Voicing`) preserve three orthogonal relationships:
     - `voicing_id: DefId`: structural onset-group identity (including staggered `strum` attacks) so `PolyLegato` voice allocation never steals or glides between sibling chord tones.
     - `TieFrom { prev_tone, glide }`: explicit per-tone/per-string continuation edge supporting both monophonic slurs and multi-string chord-to-chord slides.
     - `SyllableSpan`: independent prosodic span (`onset_consonants`, `nucleus_vowel`, `coda_consonants`, plus `following` for multi-syllable words sung on one note, returned in order by `release_phones()`), placing coda and following syllables on the final covered tone regardless of slurs or rearticulations.
2. **Layer `P` (`muz-perform` — Continuous Gesture Stream):**
   - Lowers `S` through its register bytecode VM (`PerformProgram` over `ToneTable`) into continuous `PerformedTone` and sample-accurate `GestureEvent` streams indexed by dense `ParamIdx(u16)` and structural `DefId`s. The generic performance allocates up to 16 voices. A woodwind layer has one voice, even when a polyphonic instrument shares its part. The same slot carries an explicit slur into the next fingering; a fresh attack takes ownership and ends the previous tone’s expression curves. MIDI 1.0 (`u8` velocity/CC) is strictly an edge export and plugin adapter in `muz-interchange` and `muz-plugins`.
   - Scheduled automation (`linear`, `smooth`, `step`) is exact at its target frame with no smoothing; live parameter moves (`mz desk` knobs/faders, live overrides, and `Muz2.clap` host parameter events) share a single 20 ms glide policy (`LIVE_PARAM_RAMP_SECONDS` in `muz-types`).
3. **Layer `G` (`muz-render`, `muz-graph`, `muz-rt`, `muz-kernels`, `muz-plugins`):**
   - One `DeviceSpec` catalogue (`muz_types::BUILTIN_DEVICES`, 43 built-in devices) drives `.mz` typechecking (`muz-sema`/`muz-score`), kernel instantiation (`muz-kernels`), `DeviceState`/`DAWProject` (`muz-interchange`), `Muz2.clap` (`muz-clap`), `mz devices`, and `mz desk` UI controls.
   - Each `ParamSpec` declares its range, automation capability and `ParamDomain`. The domain gives the storage and display units, enum labels and tempo policy. Each unit maps to its canonical quantity. For example, a pitch shift of `20c` evaluates to 0.2 semitones and reaches the cents slot as 20. Patches derive these domains from their declared parameter types. Device constructors and automation endpoints use the same conversion. Kernels receive dense native values.
   - `muz-render` owns the single offline render pipeline (`CompiledWorkspace` → renderable topology → performed events and vocal requests → `muz-graph` executor via fallible `try_*` APIs → latency-aligned master, track stems, bus outputs, and node captures; `RenderRequest::narrow` first reduces the topology to selected tracks or captures) shared by `mz render`, `mz stems`, `mz check --audio`, the `mz-daemon` worker, and `mz desk`'s offline renders. The desk's live playback engine keeps its own real-time block loop while building topology and events through `muz-render`, seeking by default via a 4 s kernel-reset pre-roll (`LIVE_PRE_ROLL_SECS`) with chased held notes, controllers, pitch bend, and automation (no play-time saves; also applies to hosted external plugins), or in opt-in exact (`Perfect seek`) mode via in-memory `GraphCheckpoint`s taken every 4 s within a 256 MiB per-revision budget (written in bulk across up to 8 threads for ≥ 4 MiB states into recycled or prefaulted buffers once output-ring headroom covers the estimated save, skipping saves the 4096-frame ring cannot cover; hosted external plugins catch up from frame 0). Both modes save state at seek targets, pauses, and loop starts within the same budget (pre-roll restores a saved state only within 4 s of the target), and the engine publishes 600-byte `ShmTelemetrySnapshot` frames (including 2 s peak block load and perfect-seek skipped-checkpoint counts) over `$XDG_RUNTIME_DIR/mz/telemetry.shm`.

---

## 3. Bidirectional Surface Lenses & Unified `Change`

- **Three Static Invertibility Grades (`LensKind` in `muz-score::lens`):**
  1. `Iso`: direct CST token splice for literal track/bus levels (`gain_db`/`pan`) or device parameters, preserving formatting and comments (`GetPut` holds). A fader or pan written as a plain reference to a literal (`let` or record field in the same file) is edited at that literal; any other computed expression is refused (`ParamNotLiteral`) rather than replaced. Editing a bus fed by more than one track requires explicit bus acknowledgement (`ControlOwner::SharedBus` / `LensError::SharedOwnerConflict`).
  2. `Proj`: inserts or updates a scoped `override section#k / part [bars a..b]` block (`PutGet` holds) for quantized score edits (`ScoreOverrideMode::QuantizedScore`; recorded audio/MIDI takes cannot be written back to source and are refused with `AssetTakeUnsupported`). Guarded by `BoundaryPolicy`: the language default lets incoming sustains keep ringing (`incoming = ring`); `ForbidCrossingSustains` refuses edits when tones sustain across the edit start (`LensError::CrossingSustainAmbiguity`), while `ClipIncomingSustainsAtStart` writes `[bars a..b, incoming = clip]` so incoming sustains stop at the boundary.
  3. `Opaque`: pins a scoped override against the compiled event's `SemanticHash` precondition (checked at apply time; refused with `OpaquePreconditionFailed` if the source changed) and sets `needs_generalize` for optional equivalence-checked refactoring.
- **Unified Collaboration Store:** `.muzdesk/{notes,requests,answers,changes}/<ulid>.toml` stores immutable ULID records (staged changes move to `changes/{applied,superseded,discarded}/` as their lifecycle progresses). A `ChangeRecord`'s `base_tree_digest` covers only the `.mz` files its target piece loads. Live `mz desk` audition, offline A/B renders, and CAS-guarded `mz apply` evaluate the exact same `ChangeRecord`; `mz apply` recompiles the edited piece before committing atomically (on a 32-part, 8-section, 16,384-note piece in a release build, single-part edits apply in roughly 18 ms and spine edits in roughly 160–200 ms).

---

## 4. `#![no_std]` Real-Time Safety, Caching, & Isolation

1. **Compile-Time Zero-Allocation Core (`muz-rt`):** `muz-rt` compiles under `#![no_std]` and `#![forbid(unsafe_code)]` with no `alloc`, defining `AudioKernel`, `SnapshotBlob` (with `SnapshotReader`/`SnapshotWriter`), `ProcessStatus { tail: Tail::Sounding | Tail::Silent, latency_changed }`, stereo planar `AudioBlock` (no `sample_rate` field; sample rate comes solely from `AudioKernel::reset(sample_rate)` and constructors, while block size is configured at runtime via `GraphExecutor::set_block_frames`), and wait-free `PcmRingCursors` decoupling hardware callbacks by one period from worker threads.
2. **Line-Shift-Invariant Query DB & `CompileSession`:** `QueryDb` (`muz-sema`) separates byte spans (`SourceSpanTable`) from span-free `SemanticHash` keys and memoizes declaration analysis across compiles, rebasing relative diagnostics onto shifted positions so editing comments or whitespace above a declaration recomputes nothing. `CompileSession` (`muz-score`) combines `QueryDb` with pure patch and part-body lowering memos; `mz-daemon` (up to 8 piece sessions), `mz desk`, and the collaboration store keep long-lived sessions per project, while one-shot CLI commands compile fresh.
3. **Four-Tier Frame-Bounded `RenderHorizon`:**
   - `ExactFiniteHistory { frames }`: exact window replay from `max(0, start - frames)` (FIR convolution and vocal playback).
   - `ExactCheckpoint { prefix_digest, max_interval_frames }`: exact restore from flat `SnapshotBlob` checkpoints stored in a bounded LRU cache under `$XDG_CACHE_HOME/mz/checkpoints/` (1 GiB default budget, 8 s spacing, keyed by graph/event/source digests and build identity) across native synths, `voice_patch` interpreter and bit-identical Cranelift `patch_jit`, native FX, and native SFZ/samplers.
   - `OpaqueCachedStem { input_digest }`: bounded stereo float `MZSTEM01` LRU stem cache in `$XDG_CACHE_HOME/mz/stems/` (implemented in `muz-plugins`) for external CLAP/VST3 subgraphs. A node replaying a stem, and any node that only feeds it, is left out of checkpoints, so the native graph restores around it. Native strings and woodwinds can also reuse full-piece stems after mix edits; a miss on a partial render still allows an exact checkpoint.
   - `ApproximateAudition { pre_roll_frames, noise_floor_db }`: explicit `--preview` mode only (cold start 1 s before the section, re-attacking earlier notes and omitting earlier tails; uncached plugins start cold too), never used for full renders or `mz check --audio`.
   The graph hashes ordered, versioned inputs by device path. The digest includes timing, parameter values, automation, resource and event fingerprints, reset state where available, latency and each incoming route with its upstream digest. A plugin fingerprint contributes to this key even when the host supplies its own nonzero identifier. It cannot stand in for the audio feeding the plugin. Gestures use explicit variant tags and little-endian numbers. Moving the executable or renumbering an unrelated node preserves reuse.

   The DSP ID covers the manifests and Rust source of the type, real-time, performance, kernel, graph, plugin and render crates. The audio build ID adds the workspace manifest, lockfile, compiler, target, build profile, optimization and compiler flags. These conservative keys can change on a source-only rebuild even when the rendered audio would be identical.

4. **Multi-Client Fenced Daemon & Plugin Crash Isolation:**
   - One `mz-daemon` (`crates/muz-workspace/src/bin/mz-daemon.rs`) serves `mz desk` and concurrent CLI commands over `$XDG_RUNTIME_DIR/mz/daemon.sock` (protocol v6; lock file `$XDG_RUNTIME_DIR/mz/daemon.lock` recording its PID), fencing collaboration mutations with independent edit and transport leases and `(client_id, lease_epoch, expected_revision, op_id)` (`FencedCommand`), and exposing `Status` and `Shutdown { force }` control requests driven by `mz daemon status|stop|restart` and `mz desk`'s restart recovery control.
   - Offline renders (`mz render`, `mz stems`, `mz check --audio`, external `mz devices inspect`, and eligible `mz desk` renders of saved source) run in supervised worker processes when attached to `mz-daemon` (a crashing plugin kills only the worker and reports `E0545` / `worker.crashed`). Without `--daemon`, those CLI render/inspect commands fall back to running in-process with a warning if the running daemon speaks another protocol (while `mz apply` and `mz changes rebase` still fail with `E0545` so edit leases are never bypassed). Without a daemon, offline CLI commands (including `mz dawproject --stems`) host external CLAP/VST3 plugins in an isolated child `mz plugin-host` process (reporting `E0532` on crash).
   - When the desk renders locally it runs the graph in the desk and starts a separate `mz plugin-host` child for each external plugin. This covers unsaved edits, local overrides, audio gates, CPU profiling and renders without a daemon. If a host fails the job stops. The desk never retries the plugin inside the UI process.
   - Interactive playback runs in a long-lived `mz live-engine` worker. The daemon holds its transport lease on a dedicated connection. When running standalone, Desk supervises a child over a private socket pair. The worker owns MIDI timing, audio output, the active graph and plugin editors. The UI owns source, edits, selections and decisions.
   - `muz-proto::live` stamps commands with the worker generation, lease, operation, program and revision. `muz-workspace::live` accepts one ordered acknowledgement at a time and keeps the last confirmed state. The worker compiles captured buffers and verifies dependency fingerprints before installing a graph. Telemetry distinguishes installation from the program reaching the sink. Control messages carry references to private, verified audio files for freezes and comparison clips. The live sample stream stays inside the worker.
   - Losing the engine stops playback. [Desk recovery](desk-and-collaboration.md#recover-live-playback) requires an explicit action and never substitutes an instrument. Static checks report missing plugins with `W0350` and renders report `E0532`.

---

## 5. Crate Topology & Ownership Boundaries

| Crate | Layer / Responsibility | Key Contracts |
| --- | --- | --- |
| `muz-types` | Spine: dimensional units, `ScoreTick` (`960,000` PPQ), `FormSpine`, `BUILTIN_DEVICES` (43 `DeviceSpec`s), `RenderHorizon`, `LIVE_PARAM_RAMP_SECONDS`, `DiagCode` registry, `GateMetric` / `FidelityIssue` | `#![no_std]` core + `alloc` schemas |
| `muz-rt` | Spine: `#![no_std]` zero-alloc `AudioKernel`, `SnapshotBlob`, `ProcessStatus`/`Tail`, stereo `AudioBlock`, 1-period `PcmRingCursors` | Zero `std`, zero `alloc`, `#![forbid(unsafe_code)]` |
| `muz-proto` | Spine: unified wire (`DaemonRequest`/`DaemonResponse`, protocol v6) & `.muzdesk/<kind>/<ulid>.toml` schemas (`ChangeRecord`, `FencedCommand`, `ShmTelemetrySnapshot`) | Single protocol in-process & over `daemon.sock` |
| `muz-syntax` | Lossless CST, modal `score` / `drums` / `harmony` lexer & parser, `mz fmt` | Token-and-comment-verified formatting; rejects legacy `.muz` idioms |
| `muz-sema` | Static unit/type/effect (`pure`, `asset`, `seed`) checker, lexical-`node` `patch` lowering, line-shift-invariant `QueryDb` | `SourceSpanTable` separated from `SemanticHash` |
| `muz-score` | Layer `S`: spine-first part binding, `CompileSession`, structural `DefId`s, `ScoreEvent::Voicing` × `TieFrom` × `SyllableSpan`, `Iso`/`Proj`/`Opaque` `put` lenses | Isolated single-part `mz check <part>.mz`; embedded `std/`/`packs/` fallback |
| `muz-perform` | Layer `P`: register bytecode VM (`PerformProgram` over `ToneTable`, `MAX_RADIUS = 8`), built-in & pure `.mz` modifiers in written order, `PerformedTone` & `GestureEvent` lowering, LRU voice allocation | Statically bounded neighbour radius; deterministic voice stealing |
| `muz-render` | Unified offline render pipeline: score → renderable topology → performed events & vocals → fallible `muz-graph` execution → latency-aligned captures | Shared by `render`, `stems`, `check --audio`, daemon workers, and desk offline renders |
| `muz-graph` | Layer `G`: topological wave routing, runtime block sizing (`set_block_frames`), latency compensation, `RenderHorizon` planner, bounded on-disk `CheckpointStore` | Fallible `try_*` executor API; frame-bounded causal horizons |
| `muz-kernels` | Native synths (`StudioSynth`, `Sampler`, native SFZ, `synth.string_instrument`, `synth.woodwind`, `voice_patch` interpreter & bit-identical Cranelift `patch_jit`), waveguides, convolution, `fx.stage`, FX, WavPack | Implements `AudioKernel` + `SnapshotBlob` |
| `muz-plugins` | Dedicated `main_thread` CLAP & VST3 host, child-process `mz plugin-host` isolation (`IsolatedPluginKernel`), dense `ParamIdx` queues, X11/Wayland editor bridge, bounded LRU caches (`$XDG_CACHE_HOME/mz/{stems,vocals}`), JSON-stdio vocal runner | Zero string lookups on audio threads; owns stem & vocal LRU caches |
| `muz-gates` | Embedded CMUdict prosody/slur aligner, variable-speed `sample.overrun` integral, `zone_coverage`, BS.1770 LUFS/LRA, 4x true-peak, 1/3-octave LTAS, M/S, `stem_null` | Emits typed `Vec<GateMetric>` with source locations & details |
| `muz-interchange` | Single-source `DeviceState`, `DAWProject` exporter, SMF exporter & `mz import midi` reader/part writer | Graded `Exact`/`Approximated`/`Dropped` `FidelityReport`; `--strict` gates on non-`Exact` |
| `muz-workspace` | Multi-client lease-fenced `mz-daemon` binary, journalled `.muzdesk/` store, OFD-locked `telemetry.shm`, supervised worker pool, anchor `rebase` | Supervised crash isolation for daemon renders/scans |
| `muz-clap` | `Muz2.clap` (`com.plausiblyreliable.muz2.{instrument,fx}`) | Shares `muz-kernels`, `muz-rt`, and 20 ms live-ramp policy |
| `muz-sketch` / `muz-kb` / `muzdesk` | Native `rune` + `wgpu` studio companion (`mz desk`), `FormSpine` sketch roll, virtual & ALSA MIDI keyboard, honest A/B/X comparator | Headless `--check-render` (GPU required) & `--check-engine` |
| `muz-cli` | Single `mz` binary (`check`, `eval`, `fmt`, `render`, `stems`, `dawproject`, `import`, `vocals`, `devices`, `daemon`, `desk`, `note`, `request`, `stage`, `apply`, `changes`, `docs`) | Auto-attaches to `mz-daemon` or runs in-process (isolated plugins via `mz plugin-host`) |
