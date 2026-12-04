# `mz` CLI, Rendering, Verification (`mz check`), & Interchange Reference

The single `mz` binary drives static and acoustic verification (`mz check`), formatting, checkpointed rendering, stem export, session interchange, plugin inspection, and studio collaboration.

---

## 1. Command Reference

| Command | Summary | Key Flags |
| --- | --- | --- |
| `mz check <path>` | Parse CST, check units/effects/lexical `node` rules, bind `FormSpine`, and run static `check` rules (`prosody`, `range`, `monophonic`, `overrun`, boolean `check <expr>`). | `--audio` (run acoustic rendered checks), `--section <sec#k>` |
| `mz eval <path>` | Inspect resolved `FormSpine` sections, harmony timelines, `PartScore` counts, `SessionTopology`, and (with `--json`) `part_performance`, second-resolved `timeline`, and lowered `performed` events/gestures. | `--json` |
| `mz fmt [paths...]` | Canonical lossless CST formatter preserving all comments. | `--check` exits non-zero if formatting differs. |
| `mz render <path>` | Offline audio render using `RenderHorizon` planning. | `-o/--out <wav>`, `--section <sec#k>`, `--fresh`, `--preview` |
| `mz stems <path>` | Export per-track stems (and optional `bus_<id>` bus output stems) and warm bounded WavPack stem caches. | `-o/--out-dir <dir>`, `--buses` |
| `mz dawproject <path> -o <file>` | Export a single-source `DAWProject` session bundle. | `--strict` fails on any `Approximated` or `Dropped` fidelity issue. |
| `mz vocals <path>` | Synthesize or warm cached vocal parts via configured JSON-stdio backend (`scripts/mz_vocal_worker.py`). | `-o/--out-dir <dir>`, `--fresh` re-synthesizes cached phrases |
| `mz desk [path]` | Launch the `mz desk` GPU companion UI. | `--silent`, `--scene <name>`, `--check-render <out.png>`, `--check-engine` |
| `mz note [path]` | List, inspect, or append `.muzdesk/notes/<ulid>.toml` entries. | — |
| `mz request [path]` | Create or inspect `.muzdesk/requests/<ulid>.toml` A/B checkpoints. | — |
| `mz apply <change_ulid>` | Apply a staged `.muzdesk/changes/<ulid>.toml` record via CAS guard (`< 5 ms`). | — |
| `mz docs [topic]` | Print bundled language, CLI, and collaboration documentation. | `language`, `cli`, `desk`, `architecture` |

---

## 2. Four-Tier `RenderHorizon` & Caching

Section renders (`mz render --section chorus#2`) avoid re-rendering from bar 1 whenever the audio graph supports causal frame bounds:

| Tier (`RenderHorizon`) | Behavior | Used For |
| --- | --- | --- |
| `ExactFiniteHistory { frames }` | Replays exact window from `max(0, start - frames)` | FIR convolution (`plate_body_ir`, `modal_ir`, `minphase_ir`), pure delays, unlooped samples |
| `ExactCheckpoint { prefix_digest, max_interval_frames }` | Restores flat `SnapshotBlob` arena state bit-accurately | Native synths, `patch` / `patch_jit`, all 40 native FX/racks/kits, native SFZ & `sampler.zones` |
| `OpaqueCachedStem { input_digest }` | Reuses bounded LRU stems in `$XDG_CACHE_HOME/mz/stems/` (hashing scheduled gestures, synthesized vocal audio, `.state` / `state_nih_json` bytes, and resolved plugin metadata/params). On cold `--section` renders, pre-rolls from frame 0 to preserve stateful/sequential-syllable alignment and warms the cache. | External CLAP/VST3 plugins (`--fresh` bypasses cache; offline mode sets `CLAP_RENDER_OFFLINE`) |
| `ApproximateAudition { pre_roll_frames, noise_floor_db }` | Fast pre-roll approximation | Explicit `--preview` only — **forbidden** for final masters and `mz check --audio` |

---

### Vocal Synthesis Phrases, Config & Cache

An external vocal backend renders a track one phrase at a time at a canonical 48 kHz sample rate. A phrase ends at a rest of at least `phrase_gap_s` (default 0.5 s). A phrase that would sing for more than 22 s is divided at its longest rest (of 50 ms or more) among those leaving the first part within the limit; equal rests resolve to the latest, and with no such rest the cut falls at the latest note that fits. Slurs and hyphenated words are never divided.

Both `mz` CLI commands (`mz vocals`, `mz render`, `mz stems`) and `mz desk` share one request builder, one configuration resolution order, and one phrase cache:

- **Backend resolution:** `$MZ_VOCAL_BACKEND` -> `$MZ_VOCAL_CONFIG` (if it declares `default_backend` or `backends`) -> `<piece_root>/vocals.json` -> `$XDG_CONFIG_HOME/mz/vocals.json` (`~/.config/mz/vocals.json`) -> built-in formant fallback. Relative command paths in a `vocals.json` file resolve against the directory containing that file.
- **Voice profile resolution:** `$MZ_VOCAL_CONFIG` -> `<piece_root>/vocals.json` -> `<piece_root>/voices.json` -> `$XDG_CONFIG_HOME/mz/vocals.json` -> `$XDG_CONFIG_HOME/mz/voices.json`. Voice defaults (`prompt_wav`, `prompt_text`, `control`, `cfg`, `steps`, `seed`, `phrase_gap_s`) populate the synthesis request whenever not explicitly overridden in `.mz`, and `<piece_root>/vocals.json` is forwarded as `MZ_VOCAL_CONFIG` to the spawned worker when `$MZ_VOCAL_CONFIG` is unset.
- **Shared phrase cache:** External audio is cached per phrase under `$MZ_VOCAL_CACHE_DIR` (default `$XDG_CACHE_HOME/mz/vocals`, default budget 8 GiB, overridable via `$MZ_VOCAL_CACHE_MAX_BYTES`), and every command assembles tracks from those entries (resampling in memory if live audio hardware runs at another sample rate). Built-in formant previews live in an isolated `builtin/` subdirectory (256 MiB cap) so formant fallbacks never evict external vocal renders. Without a backend, cached external phrases are preferred over the formant voice; `mz desk` loads cached external phrases immediately without blocking on GPU synthesis and offers an on-demand synthesize button for any uncached phrases.

---

## 3. Unified Deterministic Verification (`mz check`)

`muz-gates` evaluates declared `check <target>:` blocks and programmatic `check <bool_expr>` assertions, returning typed `CheckMetric` (`GateMetric`) records (`Pass`, `Info`, `Warn`, `Fail`).

- **`mz check <path>`** runs fast static checks (`< 10 ms`) without rendering audio.
- **Compile warnings** do not fail any command. `mz` commands that compile a target print them (`mz desk` does not): `W0301` (a `score` bar that does not match the meter) and `W0302` (`lyrics` syllables that do not match the notes). `mz check --json` also lists them as `compile.<code>` rows targeting `<file>:<line>`.
- **`mz check --audio <path> [--section <sec#k>]`** renders the target (or section) through the exact `RenderHorizon` graph and evaluates both static and acoustic checks.

| Rule | Phase | Description |
| --- | --- | --- |
| `check <bool_expr>` | Static (`< 10 ms`) | Programmatic assertion over pure `.mz` expressions (e.g. `check disjoint(a, b)`, `check span(bass) == 64beats`). |
| `monophonic(<tol>)` | Static (`< 10 ms`) | Ensures no two notes in the target part overlap by more than `<tol>` (e.g. `1/32beats`). |
| `prosody(max_phrase = <Time>)` | Static (`< 10 ms`) | Embedded CMUdict phoneme/syllable/slur alignment and max breath phrase duration. |
| `range(<lo>..<hi>)` | Static | Verifies every note in the target part stays within the declared pitch compass (e.g. `G3..F5`). |
| `overrun` | Static | Integrates variable-speed pitch-ratio playback over note duration to catch sample tail run-outs. |
| `lufs(<min>..<max>)` | Acoustic (`--audio`) | ITU-R BS.1770-4 integrated loudness window (`LUFS`). |
| `lra(< <max>)` | Acoustic (`--audio`) | Loudness range ceiling (`LU`). |
| `true_peak(< <max>)` | Acoustic (`--audio`) | 4x oversampled inter-sample true peak ceiling (`dBTP`). |
| `crest(> <min>)` | Acoustic (`--audio`) | Minimum peak-to-RMS dynamic crest factor (`dB`). |
| `ltas(<lo>..<hi>, <min>..<max>)` | Acoustic (`--audio`) | Long-term average spectrum energy within a frequency band (`dB`). |
| `ms_ratio(<min>..<max>)` | Acoustic (`--audio`) | Mid/side energy ratio bounds (`dB`). |
| `sub_mono_corr(< <Hz>, > <corr>)` | Acoustic (`--audio`) | Sub-bass stereo phase correlation floor (e.g., `< 150Hz, > 0.95`). |
| `stem_null(< <dB>)` | Acoustic (`--audio`) | Residual null depth comparing two renders or export roundtrips. |

---

## 4. Session Interchange (`DAWProject` & `Muz2.clap`)

- **`mz dawproject <path> -o session.dawproject --strict`:** Serializes `FormSpine`, `SessionTopology`, tracks, buses, automation, and `DeviceState` from the single 40-device `DeviceSpec` registry. `--strict` fails the command whenever any `FidelityIssue` is `Approximated` or `Dropped`.
- **`Muz2.clap`:** Ships native CLAP plugins (`com.plausiblyreliable.muz2.instrument` and `com.plausiblyreliable.muz2.fx`) backed directly by `muz-kernels` and `muz-rt`, guaranteeing stem-null parity with offline `mz render`.

---

## 5. Filesystem Layout (XDG Directories)

`muz2` keeps user data, configuration, caches, and runtime sockets outside git repositories:

| Purpose | Path |
| --- | --- |
| Installed sample packs (SFZ & multi-samples) | `$XDG_DATA_HOME/mz/packs/` (`~/.local/share/mz/packs/`) |
| User configuration, `plugins.json`, `vocals.json`, & `voices.json` | `$XDG_CONFIG_HOME/mz/` (`~/.config/mz/`) |
| Bounded LRU WavPack stem & vocal caches (`$MZ_VOCAL_CACHE_DIR` overrides vocals) | `$XDG_CACHE_HOME/mz/{stems,vocals}/` (`~/.cache/mz/`) |
| Daemon IPC socket & telemetry shared memory | `$XDG_RUNTIME_DIR/mz/` |
