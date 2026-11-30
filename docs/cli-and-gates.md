# `mz` CLI, Rendering, Gates, & Interchange Reference

The single `mz` binary drives static verification, formatting, checkpointed rendering, stem export, deterministic quality gates, session interchange, and studio collaboration.

---

## 1. Command Reference

| Command | Summary | Key Flags |
| --- | --- | --- |
| `mz check <path>` | Parse CST, check units/effects/lexical `node` rules, bind `FormSpine`, and run static prosody/range/overrun checks. | Works on a directory, `spine.mz`, or an isolated `<part>.mz`. |
| `mz eval <path>` | Inspect resolved `FormSpine` sections, harmony timelines, `PartScore` counts, and `SessionTopology`. | — |
| `mz fmt [paths...]` | Canonical lossless CST formatter preserving all comments. | `--check` exits non-zero if formatting differs. |
| `mz render <path>` | Offline audio render using `RenderHorizon` planning. | `-o/--out <wav>`, `--section <sec#k>`, `--fresh`, `--preview` |
| `mz stems <path>` | Export per-track stems and warm bounded WavPack stem caches. | — |
| `mz gate <path>` | Run static and acoustic `gate` checks and emit structured metric tables. | `--section <sec#k>` |
| `mz dawproject <path> -o <file>` | Export a single-source `DAWProject` session bundle. | `--strict` fails on any `Approximated` or `Dropped` fidelity issue. |
| `mz vocals <path>` | Synthesize or warm cached vocal parts via configured JSON-stdio backend. | — |
| `mz desk [path]` | Launch the `mz desk` GPU companion UI. | `--silent`, `--check-render <out.png>` |
| `mz note [path]` | List, inspect, or append `.muzdesk/notes/<ulid>.toml` entries. | — |
| `mz request [path]` | Create or inspect `.muzdesk/requests/<ulid>.toml` A/B checkpoints. | — |
| `mz apply <change_ulid>` | Apply a staged `.muzdesk/changes/<ulid>.toml` record via CAS guard (`< 5 ms`). | — |
| `mz docs [topic]` | Print bundled language, CLI, and collaboration documentation. | `language`, `cli`, `desk`, `architecture` |

---

## 2. Four-Tier `RenderHorizon` & Caching

Section renders (`mz render --section chorus#2`) avoid re-rendering from bar 1 whenever the audio graph supports causal frame bounds:

| Tier (`RenderHorizon`) | Behavior | Used For |
| --- | --- | --- |
| `ExactFiniteHistory { frames }` | Replays exact window from `max(0, start - frames)` | FIR convolution, pure delays, unlooped samples |
| `ExactCheckpoint { prefix_digest, max_interval_frames }` | Restores flat `SnapshotBlob` arena state bit-accurately | Native synths, `voice_patch` / `patch_jit`, native FX, native SFZ |
| `OpaqueCachedStem { input_digest }` | Reuses bounded LRU WavPack stems in `$XDG_CACHE_HOME/mz/stems/` | External CLAP/VST3 plugins (`--fresh` bypasses cache) |
| `ApproximateAudition { pre_roll_frames, noise_floor_db }` | Fast pre-roll approximation | Explicit `--preview` only — **forbidden** for final masters and `mz gate` |

---

## 3. Deterministic Gates (`mz gate`)

`muz-gates` evaluates declared `gate` blocks and returns typed `GateMetric` records (`Pass`, `Info`, `Warn`, `Fail`):

| Rule | Phase | Description |
| --- | --- | --- |
| `prosody(max_phrase = <Time>)` | Static (`< 10 ms`) | Embedded CMUdict phoneme/syllable/slur alignment and max breath phrase duration. |
| `range(<lo>..<hi>)` | Static | Verifies every note in the target part stays within the declared pitch compass (e.g. `G3..F5`). |
| `overrun` | Static | Integrates variable-speed pitch-ratio playback over note duration to catch sample tail run-outs. |
| `lufs(<min>..<max>)` | Acoustic | ITU-R BS.1770-4 integrated loudness window (`LUFS`). |
| `lra(< <max>)` | Acoustic | Loudness range ceiling (`LU`). |
| `true_peak(< <max>)` | Acoustic | 4x oversampled inter-sample true peak ceiling (`dBTP`). |
| `crest(> <min>)` | Acoustic | Minimum peak-to-RMS dynamic crest factor (`dB`). |
| `ltas(<lo>..<hi>, <min>..<max>)` | Acoustic | Long-term average spectrum energy within a frequency band (`dB`). |
| `ms_ratio(<min>..<max>)` | Acoustic | Mid/side energy ratio bounds (`dB`). |
| `sub_mono_corr(< <Hz>, > <corr>)` | Acoustic | Sub-bass stereo phase correlation floor (e.g., `< 150Hz, > 0.95`). |
| `stem_null(< <dB>)` | Acoustic | Residual null depth comparing two renders or export roundtrips. |

---

## 4. Session Interchange (`DAWProject` & `Muz2.clap`)

- **`mz dawproject <path> -o session.dawproject --strict`:** Serializes `FormSpine`, `SessionTopology`, tracks, buses, automation, and `DeviceState` from the single `DeviceSpec` registry. `--strict` fails the command whenever any `FidelityIssue` is `Approximated` or `Dropped`.
- **`Muz2.clap`:** Ships native CLAP plugins (`com.plausiblyreliable.muz2.instrument` and `com.plausiblyreliable.muz2.fx`) backed directly by `muz-kernels` and `muz-rt`, guaranteeing stem-null parity with offline `mz render`.

---

## 5. Filesystem Layout (XDG Directories)

`muz2` keeps user data, configuration, caches, and runtime sockets outside git repositories:

| Purpose | Path |
| --- | --- |
| Installed sample packs (SFZ & multi-samples) | `$XDG_DATA_HOME/mz/packs/` (`~/.local/share/mz/packs/`) |
| User configuration & vocal backend settings | `$XDG_CONFIG_HOME/mz/` (`~/.config/mz/`) |
| Bounded LRU WavPack stem & vocal caches | `$XDG_CACHE_HOME/mz/{stems,vocals}/` (`~/.cache/mz/`) |
| Daemon IPC socket & telemetry shared memory | `$XDG_RUNTIME_DIR/mz/` |
