# `mz` CLI, Rendering, Verification (`mz check`), & Interchange Reference

The single `mz` binary drives static and acoustic verification (`mz check`), expression and score inspection (`mz eval`), formatting (`mz fmt`), checkpointed rendering (`mz render`), stem export (`mz stems`), session interchange (`mz dawproject`, `mz import midi`), vocal synthesis (`mz vocals`), device and plugin inspection (`mz devices`), daemon lifecycle control (`mz daemon`), studio collaboration (`mz desk`, `mz note`, `mz request`, `mz stage`, `mz apply`, `mz changes`), and bundled offline documentation (`mz docs`).

---

## 1. Command Reference

Every public subcommand and option matches `mz <command> --help`:

| Command | Summary | Flags & Defaults |
| --- | --- | --- |
| `mz check <path>` | Compile, perform, check devices, and run static rules and assertions; render and run acoustic rules with `--audio` (or any flag that implies it). | `--resources <file>`, `--audio`, `--section <sec#k>` (implies `--audio`), `--baseline <path>` (implies `--audio`), `--save-baseline <path>` (implies `--audio`), `--json`, `--reference <TARGET=WAV>` (repeatable; implies `--audio`), `--allow-vocal-fallback`, `--daemon`, `--no-daemon` |
| `mz eval <path> [expr]` | Inspect resolved `FormSpine` sections, harmony timelines, `PartScore` counts, `SessionTopology`, and (with `--json`) `part_performance`, second-resolved `timeline`, lowered `performed` events/gestures, and `failing_checks`; or evaluate `[expr]` in `<path>`. Exits `0` even when checks fail (`mz check` is the gate). | `--json` |
| `mz tokens < piece.mz` | Read UTF-8 source on stdin and write a JSON array of `kind`, `start` and `end` fields. Byte ranges include the start and exclude the end. The compiler preserves whitespace, comments and error tokens even in an incomplete buffer. Send the whole file so score, harmony and drum syntax retain their context. |
| `mz fmt [paths...]` | Canonical CST formatter preserving all tokens and comments (normalizes whitespace and indentation; refuses with `E0149` if reformatted output would not re-lex and re-parse equivalently). | `--check` (exits `1` if formatting differs) |
| `mz render <path>` | Offline audio render to WAV (default `<piece_name>.wav`). | `-o`/`--out <wav>`, `--section <sec#k>`, `--fresh` (stems only), `--fresh-vocals`, `--receipt`, `--preview` (requires `--section`), `--only <ids>` (mix of these tracks alone; comma-separated or repeated), `--tail <seconds>`, `--allow-vocal-fallback`, `--sample-rate <8000..=384000>` (default `48000`), `--bit-depth 16\|24\|32` (default `32`), `--daemon`, `--no-daemon` |
| `mz stems <path>` | Export per-track stems (and optional `bus_<id>` bus stems) to a directory (default `<piece_root>/stems`). | `-o`/`--out-dir <dir>`, `--buses` (conflicts with `--only`), `--only <ids>` (comma-separated or repeated track/bus ids), `--section <sec#k>`, `--preview` (requires `--section`), `--format wav\|wavpack\|both` (default `both`), `--allow-vocal-fallback`, `--sample-rate <8000..=384000>` (default `48000`), `--bit-depth 16\|24\|32` (default `32`), `--daemon`, `--no-daemon` |
| `mz dawproject <path> -o <file>` | Export a `.dawproject` session bundle—or a Standard MIDI File when `<file>` ends in `.mid`/`.midi`—with a per-item fidelity report. | `-o`/`--out <file>` (required), `--strict` (exits `1` for in-scope losses), `--json`, `--stems` (render every track and embed stems as muted audio tracks; invalid with `.mid`/`.midi`) |
| `mz import midi <file.mid> --part <name>` | Write one track and MIDI channel of a Standard MIDI File as a `.mz` part file for a piece (prints to stdout unless `-o` is given). | `--part <name>` (required), `--readable <ticks>`, `--piece <path>` (default `.`), `--track <n>` (0-based; default: only track with notes), `--channel <1..=16>` (default: only channel with notes), `-o`/`--out <path>` (never overwrites an existing file) |
| `mz vocals <path>` | Synthesize or warm cached vocal parts to WAV (default `<piece_root>/vocals`) via the configured JSON-stdio backend (`scripts/mz_vocal_worker.py`). | `--track <id>`, `-o`/`--out-dir <dir>`, `--fresh` (sings every phrase again) |
| `mz devices list` | List all 43 built-in devices with categories, I/O layouts, and parameter names. | `--json` |
| `mz devices inspect <alias_or_path>` | Inspect a built-in device ID or an external CLAP/VST3 plugin alias or path. | `--json`, `--daemon`, `--no-daemon` |
| `mz devices state <alias_or_path> -o <file>` | Load an external CLAP/VST3 plugin headlessly and write its saved state (`clap.state` or VST3 `MZV3` frame) for a project `state = "..."` file. | `-o`/`--out <file>` (required), `--class <id>`, `--load <file>` (load and re-save through the plugin) |
| `mz daemon status` | Show the running `mz-daemon` (pid, socket, project, connected clients, active jobs, build mismatch, or rebuilt binary). | `--json` |
| `mz daemon stop` | Stop the running `mz-daemon` (refuses while jobs run unless `--force`; falls back to `SIGTERM`, then `SIGKILL` if unreachable or unresponsive). | `--force` |
| `mz daemon restart [root]` | Stop the running `mz-daemon` and start a fresh one for `[root]` (defaults to the stopped daemon's project, or the current directory). | `--force` |
| `mz desk [path]` | Launch the `mz desk` GPU companion UI, or run headless verification. | `--check-render <out.png>` (GPU-only, no software fallback), `--scene <name>`, `--check-engine` (with `MZ_PROFILE=full\|audition` for real-time headless engine profiling; see Section 7), `--size <WxH>` (default `1680x980`), `--silent`, `--midi-in [SOURCE]` (refused with `--silent`, `--check-render`, `--check-engine`), `--no-daemon` |
| `mz note [path]` | List, inspect, or append `.muzdesk/notes/<ulid>.toml` entries. | `--add <text>`, `--section <sec>`, `--part <part>`, `--json` |
| `mz request [path]` | List, create, or answer `.muzdesk/requests/<ulid>.toml` A/B listening checkpoints. | `--prompt <text>`, `--blind`, `--candidate <id:label[:audio_path][:recommended|false]>`, `--answer <id>`, `--pick <candidate>` (requires `--answer`), `--comment <text>` (requires `--answer`), `--json` |
| `mz stage <path>` | Stage a `.muzdesk/changes/<ulid>.toml` parameter override against the current `.mz` tree (resolves node, parameter, `--from`, and shared-bus rules before staging). | `--summary <text>`, `--node <node>`, `--param <param>`, `--from <val>`, `--to <val>` (all required), `--param-idx <idx>` (default `0`), `--local` for an independent literal or `--linked <review-id>` for the exact list printed by the first attempt, `--acknowledge-bus <bus>` (repeatable; required to edit a bus fed by more than one track) |
| `mz apply <change_ulid>` | Apply a staged parameter or score edit after checking its revision, source and scope and recompiling the affected target. | `--path <path>`, `--daemon`, `--no-daemon` |
| `mz changes list [path]` | List staged `.muzdesk/changes/` records and whether each still matches the current `.mz` tree and store revision. | `--all` (also list applied, superseded, and discarded records), `--json` |
| `mz changes rebase [path]` | Re-stage compatible edits. Review conflicts against the current source before staging a replacement. | `--daemon`, `--no-daemon` |
| `mz changes discard <change_ulid>` | Withdraw a staged record without applying it (moved to `.muzdesk/changes/discarded/`). | `--path <path>` |
| `mz docs [topic]` | Print bundled offline documentation. Use `mz docs fields` for score, performance and patch signatures. With no topic, prints the index and topic list. | Topics: `index`, `lang`, `check`, `desk`, `architecture`, `friction`, `fields`, `std`, `packs` |

### Which performance am I hearing?

Start with `track_performances[track]` in `mz eval --json`. Tracks can play the same notes differently. A synth playing `lead` might use `lead/generic` with pitch bends. A violin might use `lead/violin/1` with bow changes and vibrato on individual notes. A clarinet uses `lead/woodwind`, with one voice and explicit slurs. If several versions are audible, `ambiguous_parts[part]` lists them in a stable order. Changing the track order leaves the selection unchanged.

- `parts[part]` is the written score, including syllable spans. `part_performance[part]` gives the modifiers and source information.
- `performed[part]` always gives the generic performance used by score rules, even if the part is only routed to strings or woodwinds. Its `name` identifies the version.
- `target_performances[name]` gives the instrument-specific versions. Render preparation and coverage use each track's version. Diagnostics inspect each distinct audible version once. When there are several, a diagnostic names its version.

Each performance pairs `tones` and `allocations` in order. An allocation gives the voice slot and whether the note continues that voice. `stolen` identifies the old and new tone, slot and time in seconds. A held note was still sounding before note-off. A release tail can also lose its slot. A null `release_tail_s` keeps a released slot busy until needed. For bowed strings, `string_plan.notes` records fingering, bow and technique by tone ID. `string_ramps` gives the control movements with start and duration in seconds.

### Following a tone to source

Read `score_tone_id` from each performed tone in `performed` or `target_performances`, and look up its decimal string in all three maps on `part_performance[part]` in `mz eval --json`. `score_tone_id` matches `tone_id` except for generated hits such as rolls, which point back to their originating written tone. Each entry is a `SourceLocation` with `file` and `span`.

- `tone_sources[id]` points to the written note in `score` or `drums` notation.
- `tone_calls[id]` lists locations from the innermost definition out to the outer invocation for composed patterns.
- `tone_pitch_sources[id]` points to the pitch-producing argument or list element where known, and omits tones whose pitch source is unknown.

### Finding a beat in `mz eval --json`

Use `timeline.bars` for the conductor's clock. Each entry names the section occurrence, the global `bar`, the one-based `section_bar` and the meter. A pickup is global bar 0. Each bar and every entry in its `beats` array gives `start_tick`, `end_tick`, `start_s` and `end_s` from the start of the piece. Start is inclusive and end is exclusive. At an exact boundary, select the following beat. Beats count the denominator of the meter. Three beats of 3/8 each last half a quarter note. Use the supplied seconds during tempo ramps.

For a part with its own meter, `timeline.local_bars[part]` gives the same fields counted on the part's grid. A section can cut its last bar short. Part and conductor share a tick origin and `timeline.ppq` ticks per quarter note.

`timeline.total_s` ends the written form. The `export_tail` interval continues at the final `bpm` and `meter` without adding another written bar. Its end tick rounds to the nearest tick. With `until_silent` the endpoint is a maximum. Use the recording's frame count for its actual end. Section renders round shared boundaries to the nearest frame and round the form end up.

### Staging, Lenses, & Measured `mz apply` Timings

- **Computed-level lens policy:** A fader or pan whose level is a plain reference to a literal (a `let` binding or record field) is edited at that literal; any other computed expression is refused (`ParamNotLiteral`) rather than overwritten with a literal.
- **Change base digest:** A change record's base digest covers only the `.mz` files loaded by the target piece.
- **Measured `mz apply` latency:** Because `mz apply` recompiles the edited piece before committing, apply time scales with compilation scope. Measured on a release build against a generated 32-part-file, 8-section, 16,384-note spine piece (whose cold whole-piece compile takes about 110 ms):
  - Track fader or score override targeting one part file: ~18 ms.
  - Spine edits (bus fader, `let`, patch default) or a whole-piece score override: ~160–180 ms.
  - One-shot bus-fader `mz apply` without a running daemon (opening the store fresh): ~200 ms.

---

## 2. Exit Statuses & Diagnostic Format

Every `mz` invocation exits with one of five status codes:

| Exit Status | Meaning | Examples |
| --- | --- | --- |
| `0` | Success | Command completed (`mz eval` exits `0` even when `failing_checks` is non-empty; `mz check` is the gate). |
| `1` | Check failed | `mz check` rules or assertions failed; `mz fmt --check` found unformatted files; `mz dawproject --strict` rejected in-scope `Approximated` or `Dropped` fidelity issues. |
| `2` | Usage error | Unknown command or flag; malformed or out-of-range CLI arguments; semantic usage errors such as `--preview` without `--section`, an invalid `--tail`, a bad `--size`, a malformed or duplicate `--reference`, `--stems` with a `.mid`/`.midi` output, an unknown `mz docs` topic, a missing collaboration root, `mz request --answer` with neither `--pick` nor `--comment`, or a non-existent `mz fmt` path. |
| `3` | Compile error | Parse, semantic analysis, patch compilation, evaluation, check-rule lowering, or performance errors. |
| `4` | Runtime failure | Rendering, I/O, daemon, external plugin, vocal backend, or other runtime errors. |

Diagnostics print as `error[CODE]: message` or `warning[CODE]: message`, followed by a `--> file:line:col` location and source excerpt whenever a source span exists. Compile, performance, and device warnings never fail a command by themselves; only errors and failing check rules change the exit status.

Ordinary stdout reports handle a reader closing early, such as piping `mz eval --json` into `head`, without failing on a broken pipe. Command failures still return their non-zero exit status.

---

## 3. Daemon Attach & Plugin Crash Isolation

### Daemon Attach (`--daemon` / `--no-daemon`)

`mz apply`, `mz changes rebase`, `mz render`, `mz check --audio`, `mz stems`, and `mz devices inspect` (for external plugins) automatically attach to a running `mz-daemon` serving the project on `$XDG_RUNTIME_DIR/mz/daemon.sock` and run in-process when no daemon is up:

- `--daemon` requires a running `mz-daemon` serving the project (`E0540` when none is running, `E0541` when it serves another project, `E0543` when combined with `MZ_PROFILE`).
- `--no-daemon` forces in-process execution (`E0542` if an in-process `apply` would bypass a running daemon's edit lease).
- **Incompatible-build fallback:** Without `--daemon`, `mz render`, `mz stems`, `mz check --audio`, and external `mz devices inspect` run in-process with a warning when the daemon on the socket speaks another wire protocol (from an older or newer build), instead of failing; passing `--daemon` still fails with `E0545`. `mz apply` and `mz changes rebase` still fail with `E0545` on a protocol mismatch because editing around a daemon would bypass its edit lease.
- Static `mz check` and built-in `mz devices inspect` never contact a daemon unless `--daemon` is passed.
- `mz desk` attaches on start and spawns `mz-daemon` if none is running (locating `$MZ_DAEMON`, then `mz-daemon` next to the `mz` executable, then on `PATH`). With `mz desk --no-daemon`, the desk runs offline graphs locally and hosts external plugins in child processes.
- Daemon attach diagnostics use codes `E0540`–`E0549` (including `E0544` when worker sources differ from the client, `E0545` for daemon/worker failures, `E0546` for capture read failures, `E0548`/`E0549` when starting the daemon fails).

### Managing `mz-daemon` (`mz daemon`)

- **`mz daemon status [--json]`** reports whether an `mz-daemon` is running on `$XDG_RUNTIME_DIR/mz/daemon.sock`, along with its PID, socket, project root, connected client labels, and active job count. It also flags when the daemon is from an incompatible build, when it is running but not responding within 5 s, and when its executable was rebuilt or deleted since startup (detected from `/proc/<pid>/exe`). `--json` outputs `{ socket, running, pid, root, other_build, program_replaced, clients, jobs }`. (`mz-daemon --status [SOCKET]` remains available for combined daemon and shared-memory telemetry JSON.)
- **`mz daemon stop [--force]`** asks the daemon to shut down cleanly (`Shutdown`). Without `--force`, the daemon refuses (`daemon.busy`, listing connected clients) while worker jobs or compiles are running; with `--force`, running jobs are cancelled (their clients receive `worker.cancelled`). Once accepted, the daemon stops accepting new connections, refuses new jobs (`daemon.shutting_down`), waits up to 10 s for running jobs to end, removes its socket, and exits. If the daemon cannot handle the request (incompatible build), does not answer within 5 s, or has not exited within 15 s after accepting, `mz daemon stop` locates its process from the PID recorded in `$XDG_RUNTIME_DIR/mz/daemon.lock` (or from the process table for an older daemon serving the socket), verifies the process is `mz-daemon` (never signalling an unrelated process), and sends `SIGTERM`, followed by `SIGKILL` 3 s later if it still has not exited.
- **`mz daemon restart [root] [--force]`** stops the running daemon as `mz daemon stop` does and starts a fresh `mz-daemon` (via `$MZ_DAEMON`, sibling `mz-daemon` next to `mz`, or `PATH`) for `root`, defaulting to the project the stopped daemon served, or the current directory.

### Plugin Crash Isolation & No Substitution

- **Offline renders are isolated:** Offline `mz render`, `mz stems`, `mz check --audio`, and `mz dawproject --stems` host external CLAP/VST3 plugins out-of-process in a child `mz plugin-host` process (an internal hidden subcommand of the same `mz` binary). A crashing plugin fails the command with `E0532` (exit `4`) instead of taking `mz` down. When attached to `mz-daemon`, those commands and `mz devices inspect` run inside supervised daemon workers (reporting `E0545` / `worker.crashed` with the worker's stderr tail).
- **Desk offline renders** use supervised daemon workers for eligible saved source. For local renders, including unsaved edits and CPU profiles, each external plugin runs in its own `mz plugin-host` process. If a host crashes or times out, the job fails.
- **Live playback.** Desk starts a separate engine for audio, MIDI and plugin windows. A failed engine stops playback. Keep editing or [restart from a confirmed state](desk-and-collaboration.md#recover-live-playback). Use matching builds of `mz` and `mz-daemon` and restart both after upgrading the protocol.
- **No plugin substitution:** External plugins are never silently replaced by a built-in synth. A missing or uninstalled external plugin raises warning `W0350` at static `mz check` and fails with `E0532` at render time.

---

## 4. Rendering, Section Exactness, Output Formats, & Caching

### Keep a recording receipt

Run `mz render piece.mz -o take.wav --receipt` to write `take.wav.receipt.json`. For a passage add `--section verse`. The CLI reports how each stem or vocal phrase was obtained. A missing plugin stem can require the whole piece to run before the requested interval starts. The progress display labels those two passes separately.

Keep the WAV and its receipt together. Compare `sha256sum take.wav` with `file_sha256` before accepting a take. The separate `pcm_sha256` covers interleaved little-endian stereo float samples before conversion or dither. A missing receipt, unknown version or mismatched file hash leaves a recording **unverified**. A matching file hash identifies the audio. It does not certify a listening decision.

Compare the receipt's `identity` with `recording_identity` in `mz eval --json` for the source, imported modules, timeline and audio build. An overridden tail changes the effective timeline. A comment can change the source hash while leaving `realization_sha256` and the audio unchanged. The receipt also records the sample rate, block size, start and end frames, actual tail, overrides, external inputs, warnings and cache decisions. A missing resource fingerprint means that file could not be verified. Plugin fingerprints cover resolved settings, state and the loaded binary. They cannot describe dependencies a third-party plugin keeps private.

For exact sections, `exactness.Exact.from_checkpoint` gives the resumed frame or `null` for replay from the beginning. A preview records the pre-roll origin instead. Compare stem keys to distinguish a new input from a damaged entry under an existing key. A downstream hit can make an earlier node unnecessary. A missed native stem can also run only for the requested range without writing a new entry.

Optional `cache[path].pcm_sha256` appears on `native_stem` and `plugin_stem` entries when stem PCM is captured or read. It is the SHA-256 of interleaved little-endian stereo float32 samples over the whole processing stream, including latency priming, final flush and the full tail zero-padded after silence. Each stem key includes total graph latency, and same-key replay preserves those exact samples. Compare the top-level `pcm_sha256` separately for the actual master output, since fresh executions of third-party plugins can vary.

### Four-Tier `RenderHorizon`, Checkpoints, & Section Renders

| Tier (`RenderHorizon`) | Behavior | Used For |
| --- | --- | --- |
| `ExactFiniteHistory { frames }` | Replays exact window from `max(0, start - frames)` | FIR convolution (`fx.convolution`) and vocal playback (`vocal.synth` playing from the vocal phrase cache) |
| `ExactCheckpoint { prefix_digest, max_interval_frames }` | Restores flat `SnapshotBlob` arena state bit-accurately from `$XDG_CACHE_HOME/mz/checkpoints/` | Native synths, `patch` / `patch_jit`, all other built-in effects, racks, kits, and native SFZ / `sampler.zones` samplers |
| `OpaqueCachedStem { input_digest }` | Reuses bounded LRU `MZSTEM01` stems in `$XDG_CACHE_HOME/mz/stems/` (keyed by gestures, vocal audio, plugin state, and resolved metadata/params). Offline renders set `CLAP_RENDER_OFFLINE`; `--fresh` bypasses the cache. | External CLAP/VST3 plugins |
| `ApproximateAudition { pre_roll_frames, noise_floor_db }` | Cold start 1 s before the section | Explicit `--preview` only — never used by `mz check --audio` |

The stem store holds full-piece stereo audio for external plugins, `synth.string_instrument` and `synth.woodwind`. Its `.mzstem` files start with `MZSTEM01`. Each channel uses constant, raw or packed bit differences in blocks of up to 4,096 frames. The metadata carries a SHA-256 checksum. Exporting stems as WAV or WavPack is independent of this store.

`mz render --fresh` bypasses native and plugin stem reads. It plays cached vocal phrases, so a singing backend runs only for phrases missing from the cache. `--fresh-vocals` bypasses external and built-in vocal reads and calls the backend for every phrase. Give both to bypass everything. New audio can still populate those caches. Exact section checkpoints remain eligible. For a reference rendered from frame zero, use a fresh full render and compare the corresponding frames.

A later note edit can preserve an earlier native checkpoint. The renderer compares the events each processor already consumed, including lookahead on every input. A glide, expression ramp or sustained note counts as soon as it begins. Its earlier effect can rule out reuse even if you only edited a later phrase. Tempo, routing, automation definitions, device settings and frozen audio are checked in full. Opaque graphs keep the whole performance in their key.

In the receipt, `requested_prefix` identifies the candidate on the processing block containing the section start. It can match across two versions whose `realization_sha256` differs. Check `from_checkpoint` for the position actually restored. If the candidate fails verification, playback can resume from an older matching checkpoint or start at frame zero.

A cached stem depends on the audio build, sample rate, processing block size, upstream routing, device latency and performed input. Plugin keys also include the binary contents, state, resolved parameters and offline mode. A change to a native instrument invalidates the plugin stems it feeds. Moving the same executable leaves its audio build ID intact.

The disk stem cache has a separate allowance for building new entries. Each render can hold up to 256 MiB of raw stereo samples for cache misses, giving external plugins priority over native instruments. A missed stem that does not fit runs live in the offline graph and skips the cache write. Its exact section replays the prefix, because a plugin that runs cannot restore its state. A plugin replaying a stem, on a track or a bus, needs none: the native graph around it restores from a checkpoint. This limit covers pending cache writes only. Cache hits, plugin state and requested outputs have separate memory costs.

Disk caches have separate limits. A damaged checkpoint or stem triggers exact replay. A damaged vocal take requires fresh synthesis for that phrase under the current vocal policy. Read-only stem and phrase stores can still serve verified hits.

| Cache | Default allowance | When a write fails |
|---|---:|---|
| Section checkpoints | 1 GiB | Continue rendering and report the problem |
| Plugin, native string and woodwind stems | 4 GiB | Use the rendered audio for this job |
| External vocal phrases | 8 GiB | Use the synthesized take for this job |
| Built-in vocal previews | Up to 256 MiB, separate from external phrases | Use the generated preview for this job |
| Desk bounces | 2 GiB under `$XDG_CACHE_HOME/mz/bounces/` | Play the current bounce from memory. Render it again to recall it later |
| Desk freezes | 2 GiB per project under `.muz-freeze/` | Leave the strip live if the freeze cannot be saved. Active freeze audio stays pinned |

Desk checks the source snapshot, mix, rate, audio build, sample and plugin inputs before reusing a bounce or freeze. It also checks the configured singer and cached phrase audio. If a required external take is missing, Desk renders again. Selecting an older bounce from history plays its saved audio, subject to a checksum check.

`W0366` explains why a checkpoint could not be used. For a processor that cannot restore state, look for its device path, track and destination bus or owning bus. When the device has a source constructor the CLI underlines it, and Desk reports its file and byte span. Generated devices can lack a written location. Exact playback still includes earlier notes and effects, so a fallback can take longer.

- **Exact section renders (`--section <sec#k>` or unique section name):** Output is sample-identical to the same frames of the full render. Kernel state is restored from `SnapshotBlob` checkpoints under `$XDG_CACHE_HOME/mz/checkpoints/` keyed by the prefix digest (folding in topology, device config, events, frozen stems, and SFZ/sample/IR source digests; invalidated by changes to the audio build or DSP source). When no valid checkpoint exists (or when the graph contains un-frozen external plugins), the prefix renders from frame 0 and writes checkpoints where supported. Notes struck before the section that sustain into it, reverb/delay tails, and pickups are heard. The final section includes the piece's tail.
- **Approximate preview (`--preview`):** Explicit fast audition mode of `mz render` and `mz stems` that starts cold 1 second before the section: earlier notes sounding across the boundary are re-attacked, earlier tails are missing, and compressors, LFOs and other state start fresh. External plugins with a cached stem play it; the others start cold too, without a pass over the whole piece. `mz stems --preview` prepares only what the exported tracks and buses need, sidechain sources included, so the files match a preview of the whole piece. External vocals still render every phrase of the parts that are prepared. `--preview` requires `--section` (otherwise exit `2`), states that it is approximate in its output, and is never used by `mz check --audio`.
- **Selected tracks (`mz render --only <ids>`):** Renders the mix of the named tracks through the buses, sends and master chain they use; a kit track brings its pads, and `drums.kick` names one pad. Other tracks are not prepared, except those that key a sidechain on that path, which stay out of the mix. Shared bus and master dynamics therefore react to the named tracks only, and a sidechain keyed by a bus the named tracks pass through hears only them there. Works with full, exact and preview renders; an exact section is exact for this mix and keeps its own checkpoints. To balance a few players in one passage, use `mz render piece.mz --only gtr_l,gtr_r --section chorus#2 --preview`, or `mz stems` with the same flags for one file per track.
- **Latency alignment:** Offline master, track stem, bus stem, and section renders trim total graph latency (plugins, inserts, instruments, lookahead limiters) from the start and extend the render end by the same amount, so stems sum to master and a beat-0 transient lands on sample 0.
- **Automation vs. live parameter smoothing:** Scheduled automation (`linear`, `smooth`, `step`) is applied at its exact frame with no de-zipping. Live parameter moves (desk knobs/faders, live overrides, and `Muz2.clap` host parameter events) glide over 20 ms using one shared policy.

### Output Formats (`mz render` & `mz stems`)

- `--sample-rate <Hz>`: `8000`–`384000` Hz (default `48000`).
- `--bit-depth 16|24|32`: WAV sample format — `16` (dithered integer), `24` (integer), or `32` (32-bit float, default). Any clipping when writing integer WAV raises `W0354`.
- `mz stems`: `--format wav|wavpack|both` (default `both`). WavPack stems are always 32-bit float. `--buses` writes `bus_<id>` stems alongside track stems (conflicts with `--only`); `--only <ids>` restricts output to named tracks and buses. Stem files stream through `.partial` files and rename atomically on completion.

### Inspect playback resources

Run `mz check piece.mz --resources resources.json` before a render. The command writes a separate JSON file even when you use `--json` for the gate metrics. It inspects the compiled score and existing cache before any requested audio pass. To see a new take, run the check again after `mz vocals`.

Look up a device in `instruments` and follow each `sample` index into the shared `samples` array. A zone’s `range` gives low and high MIDI keys followed by low and high velocities. An SFZ program lists its sources in first-read order, including recursive includes and overlays. Zone locations refer to that list by index and one-based line. Switches identify articulations. Named mappings carry hashed names, the default selection and controller values. If an include fails, the report retains the sources reached and points to the failing directive.

- `verified` on a sample means both channels decoded with finite values and at least one sample was nonzero. This alone cannot tell you whether a particular note triggers it. `silent` marks zero data or an explicit SFZ `*silence` region. `unavailable` covers missing or unreadable inputs. Check the usual diagnostics for locations and invalid device settings.
- `plugins` lists binary and initial state hashes. Verification here means the selected files were readable, with inline state taking precedence over file state. The check never hosts the plugin. It cannot verify state acceptance, licensing or what you will hear.
- A cached singing phrase can be `verified` or `silent`. An uncached external phrase stays `unverified` unless a missing dependency makes it `unavailable`. With no backend configured, `substituted` marks the automatic formant preview. An explicit formant selection reads `builtin`.

In `vocals`, find the track, then the group and phrase. Each phrase has a `start_frame` on the group’s sample clock (negative when its lead-in starts before the song), a padded length in frames and the local note times. Use the zero-based note index to match `notes` to `worker.notes`. The score supplies the current `tone_id` and `score_phones`. Identical phrases at different points in the piece can share a recording.

- `uncached` gives the requested cut. `builtin` shows how the score would be split for a worker. The built-in voice synthesizes the track as a whole.
- `cached_audio_only` means the recording has no validated alignment. An older worker can still supply audio.
- `cached_aligned` shows the phones sent to the model after pronunciation lookup, overrides, slurs and coda placement. Each phone has a syllable number starting at zero within the phrase. `default_vowel` flags a failed lookup. Worker times count microseconds from the start of the padded phrase. These are synthesis instructions. Listen to the recording to judge diction.

The worker reports the control mode it used, any reason for switching modes and content hashes of the model and prompt when available. The backend digest covers configuration and the files named in `fingerprint_paths`. Each phrase key also covers the files in `depends`. Naming none in either leaves the model `unpinned`. With `declared_inputs`, check that they include every file that could change the sound. A hash on a cached take describes the previous synthesis. It cannot detect changes to undeclared files.

The report omits command lines, prompt text, lyrics and local file paths. Track and part names, note times and phonemes can still identify music. Review them before sharing.

### Vocal Synthesis Phrases, Config, Cache, & Fallback

An external vocal backend renders a track one phrase at a time at 48 kHz. A phrase ends at a rest of at least `phrase_gap_s` (default `0.5 s`). A phrase longer than 22 s splits at its longest rest of at least 50 ms that keeps the first half within the limit (ties break to the latest rest; without such a rest, the cut falls at the latest note that fits). Slurs and hyphenated words are never split.

In batch mode, the external vocal worker respects written `0`, `1`, and `2` stress suffixes through the scored phones for the word and its slurs. Unmarked words remain on the worker's own G2P. Unsupported explicit stress fails with an error.

By default `mz vocals` writes one WAV per part. If two vocal tracks play the same part, select one with `mz vocals piece.mz --track lead_double`. The file is then named `lead_double.wav`. An instrumental layer on the part has no effect on that choice. An unrouted vocal part uses the generic performance.

During live playback, a filled dot in the Desk vocal inspector means cached singing. A hollow dot marks an uncached phrase that plays with a built-in preview. A dash marks a track without an external singer. The phrase tooltip names the source. When a part mixes cached singing with built-in previews, `W0363` reports the mix. A cache hit says which audio is available. It says nothing about listening approval.

Desk reads the syllables from the written score. It follows the active notes of each audible track using that track's performance and builds phrase requests with that singer's settings. The same chord can have fewer active notes on a rolling bow than on a keyboard.

`mz vocals`, `mz render`, `mz stems`, `mz check --audio`, and `mz desk` share one request builder, one resolution order, and one phrase cache:

- **Backend resolution:** `$MZ_VOCAL_BACKEND` -> `$MZ_VOCAL_CONFIG` (if it declares `default_backend` or `backends`) -> `<piece_root>/vocals.json` -> `$XDG_CONFIG_HOME/mz/vocals.json` (`~/.config/mz/vocals.json`) -> built-in formant voice when no backend is configured. Relative command paths in `vocals.json` resolve against the directory containing that file.
- **Voice profile resolution:** `$MZ_VOCAL_CONFIG` -> `<piece_root>/vocals.json` -> `<piece_root>/voices.json` -> `$XDG_CONFIG_HOME/mz/vocals.json` -> `$XDG_CONFIG_HOME/mz/voices.json`. Voice defaults (`prompt_wav`, `prompt_text`, `control`, `cfg`, `steps`, `seed`, `phrase_gap_s`) fill in unset `.mz` options; `depends` adds to the files the score lists; `<piece_root>/vocals.json` is forwarded as `MZ_VOCAL_CONFIG` to spawned workers when `$MZ_VOCAL_CONFIG` is unset. A `vocals.json` voice profile missing a required field is an error naming that field.
- **Shared phrase cache:** External renders cache per phrase under `$MZ_VOCAL_CACHE_DIR` (default `$XDG_CACHE_HOME/mz/vocals`, default budget 8 GiB, overridable via `$MZ_VOCAL_CACHE_MAX_BYTES`). A phrase is identified by its notes, words, `take` and voice settings, wherever it sits in the piece, and by the content of the prompt recording and of every file named in `depends` (per voice) or `fingerprint_paths` (per backend). List the backend's own settings, pinned takes and code there: a change to an unlisted file keeps the old clips. A listed path may be a directory (links are followed, `__pycache__` is skipped). A missing one is an error when an external backend sings. Built-in formant previews live in an isolated `builtin/` subdirectory (256 MiB cap) so previews never evict external renders.
- **Vocal fallback behavior:**
  - **No backend configured** (no `$MZ_VOCAL_BACKEND` and no `vocals.json` backend) or `MZ_VOCAL_BACKEND=builtin`: vocal parts are sung by the built-in formant voice and emit warning `W0363` (lyrics are not intelligible).
  - **Configured backend fails** (missing worker, crash, missing prompt WAV, bad output): `mz render`, `mz stems`, and `mz check --audio` fail with `E0522` (exit `4`) unless `--allow-vocal-fallback` is given. With `--allow-vocal-fallback`, the built-in voice sings the failed parts, warning `W0364` is emitted, `mz render` and `mz stems` print a fallback notice, and `mz check --audio` adds a `WARN` row `render.vocal_fallback` on `master`.
  - `mz dawproject --stems` and `mz vocals` never fall back on backend failure (`E0522`).

---

## 5. Unified Deterministic Verification (`mz check`)

`muz-gates` evaluates declared `check <target>: ...` rules and programmatic `check <bool_expr>` assertions, returning typed `GateMetric` records (`Pass`, `Info`, `Warn`, `Fail`) with optional source `location` and typed `detail` fields in `--json` output.

- **Static `mz check <path>`** compiles the piece, lowers performed tones, verifies devices/patches, and runs static rules without rendering audio. On a desktop machine, the shipped examples check well under a second.
- **Warnings:** Compile, performance, and device warnings (`W0301` bar-length mismatch, `W0302` lyric/note count mismatch, `W0322` conflicting ignored imported spine clock, `W0350` missing external asset or plugin, `W0351` ignored expression lane, `W0352` keyswitch selecting nothing, `W0353` unanswered keys, `W0357` notes past explicit tail, `W0358` note clamped at start, `W0359` voice stolen, etc.) print as diagnostics and do not fail a command on their own. `mz check --json` lists compile/perform/device warnings as `compile.<code>` rows.
- **Acoustic `mz check --audio <path>`** renders the piece (or `--section <sec#k>`, always exact—never `--preview`), evaluates both static and acoustic checks, and appends master `telemetry.*` measurements.

Only in-scope acoustic rules request track and bus audio. A part rule follows the one track that plays it. A part on several tracks needs an explicit track target. A master-only check still renders the mix and reports all nine master measurements. It retains no track stems for analysis.

Checks measure each signal as the renderer produces it. The meter keeps filter state, overlapping analysis windows and loudness history. A null check also uses a temporary file for the right channels so both the residual and the reference hash keep their original channel order. The system releases that file when the check ends or restarts. Daemon protocol v6 returns measurements to the client without transferring audio for check jobs.

For a part rule, pass the written part name in `--reference`, even when the sound comes from a differently named track. The CLI checks duplicate and undeclared reference names on every run. It opens a WAV only when a resolved target needs it in the selected scope.

Read the report from the top. Failures come first, followed by unverified checks and warnings. An unverified check lacks an input, such as an installed sampler or a reference recording. A dash takes the place of the missing value. A measured row shows a value with no pass condition. Desk uses the same distinctions.

In JSON, `status` is one of `Failed`, `Unverified`, `Warned`, `Passed` or `Measured`. The `severity` field still determines the exit code. When two vibrato modifiers overlap, the text report groups repeated occurrences by part, section and the source locations of both modifiers. It shows a count and the first example. JSON keeps every occurrence, with the earlier modifier and affected note count under `detail.Diagnostic`.

### Compare two renders

Save the original run, edit the score, then compare the new run with the saved one. Both commands render audio. Keep the original file until you finish the comparison.

```sh
mz check . --audio --save-baseline before.json
mz check . --audio --baseline before.json --json
```

The saved object contains the declared piece name, SHA-256 digests of the compiled sources and checking executable, and a `metrics` array. The digests tell you which run produced the file. They can change between runs. The ordinary `--json` report remains an array.

A delta is the current measurement minus its previous value. The piece, target, measurement, section and analysis settings must match. Audio rows record the sample rate, first frame and length of the measured window. Frequency bands and correlation cutoffs are part of the measurement. Stem null checks identify the decoded reference samples, so moving the same WAV is safe. Changing a limit can change the verdict without losing the comparison.

A dash (`null` in JSON) means there is no comparable finite value. Assertions, diagnostics and unevaluated checks have no delta. When audio deltas are omitted because the analysis scope does not match the baseline, `mz check` writes one informational message to stderr naming the differing scope fields such as `sample_rate`, `start_frame` or `frames`, even with `--json`. That notice does not change the exit status or the stdout JSON array. Repeated checks of the same measurement may use different limits. If their values disagree, or the baseline belongs to another piece, the command fails and prints the absolute results without deltas. For older files containing only an array, rerun the original source with `--save-baseline` at a new path. Keep archived files intact.

### Targets, Comparators, Units, & `scope`

- **Valid targets:** A declared part, track, bus, or `master` (unknown target is `E0419`). A name shared by a track and a part means the track. Score rules (`prosody`, `range`, `monophonic`, `overrun`/`sample_overrun`, `zone_coverage`) require a part or track (`E0420` on a bus or `master`) and judge **performed tones** (after `with` modifiers). Acoustic rules resolve to `master`, a track or bus stem, or the stem of the single track playing a part; an unrendered target or a part routed to multiple tracks fails as `target.unresolved`.
- **Comparators:** Every numeric bound rule honours its written comparator: `< x` or `<= x` (ceiling), `> x` or `>= x` (floor), or `a .. b` (inclusive window). Passing a bare scalar to a bound rule is `E0415`. Bare scalars are accepted only for `prosody(max_phrase)`, `monophonic(tolerance)`, and the `sub_mono_corr` cutoff (which also accepts `< x`).
- **Units:** Bare numbers are read in the rule's own unit (seconds for `prosody`, quarter-note beats for `monophonic`, MIDI note numbers for `range`, Hz for `ltas` and `sub_mono_corr` cutoffs, and `LUFS`/`LU`/`dBTP`/`dB`/correlation respectively). Mismatched dimensions or suffixes are `E0414` (`lufs` requires `LUFS`; `lra` accepts `LU` or `dB`; `true_peak` accepts `dBTP` or `dB`).
- **Acoustic `scope`:** Every acoustic rule accepts an optional named argument `scope = full | section | any | "<section>" | "<section#k>"` (default `any`). Invalid scopes or unknown section names are `E0421`.
- **Non-finite audio & silence:** Non-finite audio stops the render as a failed `render.non_finite` check (and any non-finite measurement fails). Silence fails `lufs`, `lra`, `crest`, `ms_ratio`, `ltas`, and `sub_mono_corr`; `true_peak` of silence reads the `-240 dB` floor.
- **Check-rule diagnostics:** Malformed declarations fail compilation (exit `3`) with `E0410`–`E0423` (unknown rule, argument count, unknown/duplicate argument, wrong unit, unsupported comparator form, non-numeric argument, argument eval error, invalid bound, unknown target, score rule on bus/master, invalid scope/section, non-boolean assertion, non-string assertion message) or `E0401` (assertion evaluation error without a specific evaluator code).

### Rule Reference

| Rule | Phase | Arguments & Accepted Forms | Description |
| --- | --- | --- | --- |
| `check <bool_expr> [, <msg>]` | Static | Boolean expression; optional string message | Programmatic assertion over pure `.mz` expressions. A false assertion fails `mz check` as an `assert` metric (showing evaluated comparison operands) without blocking `mz eval` or `mz render`. |
| `prosody([max_phrase =] <Time>)` | Static | Optional scalar `s`/`ms` (default `5.5s`), positional or named `max_phrase` | Embedded CMUdict syllable/slur/stress/consonant-cluster/coda alignment and maximum breath phrase duration on performed tones. |
| `range(<bound Pitch>)` | Static | Bound (`< x`, `<= x`, `> x`, `>= x`, `lo..hi`) in pitch or MIDI | Verifies every performed note pitch stays within the declared bound (e.g. `G3..F5`). |
| `monophonic([<Beats>])` | Static | Optional scalar in `beats`/`ticks` (default `0`) | Verifies no two simultaneous performed notes overlap by more than the tolerance, measured in performed seconds (ties continuing a note are excluded). |
| `overrun` (alias `sample_overrun`) | Static | None | Integrates variable-speed pitch-ratio playback (across glides and ties) against `sampler.zones` WAV/FLAC lengths only. Warns if the target has no `sampler.zones` instrument or an unreadable sample. |
| `zone_coverage` | Static | None | Fails when performed notes have no matching zone in `sampler.zones`, or in `sampler.sfz` when explicitly declared. On `sampler.sfz`, it checks resolved key and velocity ranges statically (including includes and device options), counting keyswitch notes as covered with no dynamic checks or sample decoding, and reports `Unverified` if unreadable. Undeclared `sampler.zones` warnings and `W0353` remain unchanged. |
| `lufs(<bound LUFS> [, scope = ...])` | Acoustic | Bound in `LUFS`; optional `scope` | ITU-R BS.1770-4 integrated loudness. |
| `lra(<bound LU> [, scope = ...])` | Acoustic | Bound in `LU` or `dB`; optional `scope` | ITU-R BS.1770 loudness range. |
| `true_peak(<bound dBTP> [, scope = ...])` | Acoustic | Bound in `dBTP` or `dB`; optional `scope` | 4x oversampled inter-sample true peak. |
| `crest(<bound dB> [, scope = ...])` | Acoustic | Bound in `dB`; optional `scope` | Peak-to-RMS dynamic crest factor. |
| `ltas(<lo>..<hi>, <bound dB> [, scope = ...])` | Acoustic | `Hz` window `lo..hi`, then `dB` bound; optional `scope` | Long-term average spectrum energy in a frequency band. |
| `ms_ratio(<bound dB> [, scope = ...])` | Acoustic | Bound in `dB`; optional `scope` | Mid/side energy ratio. |
| `sub_mono_corr(<cutoff>, <bound corr> [, scope = ...])` | Acoustic | `Hz` scalar or `< x` cutoff, then `-1..1` bound; optional `scope` | Sub-bass stereo phase correlation below cutoff (e.g. `< 150Hz, > 0.95`). |
| `stem_null(<bound dB> [, scope = ...])` | Acoustic | Bound in `dB`; optional `scope` | Residual null depth against a WAV supplied via `--reference <TARGET=WAV>`. Reports Unverified without a reference and Failed for unequal frame counts. A passing tolerance still permits small differences. Compare PCM directly to prove exact equality. |

---

## 6. Session Interchange (`DAWProject`, SMF, `mz import midi`, & `Muz2.clap`)

### DAWProject & Standard MIDI Export (`mz dawproject`)

Editable notes in both formats use the generic performance, including timing and velocity changes from `with`. Two tracks playing the same part get the same editable notes. Bow choices, string-specific releases and individual string control movements belong to the instrument performance. Use `--stems` on a DAWProject export to keep each track's rendered version alongside the editable notes.

`mz dawproject <path> -o <file>` exports a session. Choose a `.mid` or `.midi` destination for a performance-only Standard MIDI File. To decide whether the result will serve your purpose, read both lists in the report.

- **Strict blockers** are `Approximated` or `Dropped` items within the chosen format. For MIDI these include timing beyond the file’s resolution, unsupported gestures and lost note expression. A lost solo instruction also blocks strict export because it changes which parts would sound. For DAWProject the device graph and its automation are in scope too.
- **Outside the format** lists content that the file cannot represent by design. MIDI leaves behind instruments, inserts, sidechains, audio routing, graph automation and mix settings. A successful strict MIDI export can still require you to rebuild the mix.

`--strict` exits with status 1 if the first list has any entries. Refusal leaves the destination absent or unchanged. With `--json`, stdout carries `format`, `strict`, `exported`, `passes_strict`, all in-scope `issues`, the `strict_blockers` subset and `outside_format`, including on refusal. Without the flag, the CLI prints both counts and lists losses by code and path.

DAWProject export covers the following session data.

- `FormSpine`, `SessionTopology`, tracks, buses, automation, and `DeviceState` from the 43-device `BUILTIN_DEVICES` catalogue.
- Native devices and `patch` devices travel as `Muz2.clap` instances (`Exact` / `device.muz2_state`), except `patch` devices referencing external sample files (`Approximated` / `device.asset_external`) and devices carrying rack/kit/zone/IR specs (`Approximated` / `device.unhosted_spec`).
- Track `Mute` is always written `false`; sends and bus pan come from `.mz` topology only.
- Scheduled automation that a host delivers as smoothed parameter changes is reported as `automation.host_smoothed` (`Approximated`); automation targeting devices inside an `fx.rack` is reported as `automation.unmapped_param` (`Dropped`).
- `--stems` renders every track at 48 kHz (without vocal fallback) and embeds the stems as muted audio tracks inside the `.dawproject` archive.
- Writing to a `.mid` or `.midi` path exports a Standard MIDI File (30,000 ticks per beat) with its own fidelity and outside-format report (`--stems` is refused with exit `2`).

For automated Muz2 parameters, both the parameter and its points use a linear fraction of the range advertised by the CLAP instrument or effect. The preset keeps the original units. A point outside the advertised range is clipped to the nearest endpoint and reported as `automation.out_of_range` (`Approximated`).

DAWproject names each CLAP or VST3 preset by the SHA-256 digest of the complete file. Identical presets share one archive member. A changed preset gets a new filename so a host that caches extracted files can distinguish successive imports.

Each `ClapPlugin` in `project.xml` links to a `.clap-preset` when it carries state. The file uses the layout observed in a Bitwig export. It begins with ASCII `clap`, a four-byte big-endian length and that many UTF-8 bytes matching the XML `deviceID`. The remaining bytes are the plugin’s state. For `Muz2.clap` they start with `MZDS`. The XML comment keeps the same raw chunk in base64.

An external CLAP device can use a raw state file or a matching `.clap-preset`. Export preserves an existing preset envelope exactly once. A malformed header or a conflicting device ID drops the state and blocks strict export. To inspect a preset through its plugin, use `mz devices state` with `--load`. The resulting state file contains the plugin’s raw bytes.

### Standard MIDI Import (`mz import midi`)

`mz import midi <file.mid> --part <name> [--piece <path>] [--track <n>] [--channel <1..=16>] [--readable <ticks>] [-o <out.mz>]` writes one track and MIDI channel of a Standard MIDI File as a `.mz` part file bound to the target piece's form and bars:

- Refuses to merge notes from multiple tracks or channels (require `--track` / `--channel` when more than one has notes).
- Never overwrites an existing `--out` file.
- Reports non-imported or adjusted items (controllers, pitch bends, tempo/meter mismatches, rounded velocities, notes trimmed at section ends) to stderr.

By default the writer keeps performed note lengths with `.gate(100%)`. For example, a whole note played at 92% gate returns as `c4:92/25 r:8/25`. To try recovering simpler notation without moving either sounding edge, use `mz import midi take.mid --piece piece.mz --part take --readable 0`. In this example you get `c4:w` with `.gate(92%)`.

The number after `--readable` is the maximum error for **each** onset and release in canonical ticks (960,000 per beat). For example, 9,600 ticks is one hundredth of a beat. The importer rounds attacks to the nearest thirty-second from each section start, tries named durations and chooses a whole percentage gate for each section. It minimizes the largest release error and favors a larger gate on ties. The result is an inference. MIDI does not record what the player saw on the page.

The importer compiles and performs the proposed part, then prints each key, original start tick, gate and signed timing errors to stderr. Positive errors mean later. It refuses to write when timing exceeds the budget, the note count or pitch changes, the input has ambiguous or rounded positions, or a note would need trimming at a section boundary. Omit `--readable` to return to performed lengths.

### `Muz2.clap`

`crates/muz-clap` builds native CLAP plugins (`com.plausiblyreliable.muz2.instrument` and `com.plausiblyreliable.muz2.fx`) directly from `muz-kernels` and `muz-rt`.

What the test suite establishes for `Muz2.clap`:
- Replaying a strict `DAWProject` export—covering a custom `patch` instrument, a built-in instrument, built-in and `patch` insert FX, track faders (gain and pan), a bus with inserts, and a master chain—through `Muz2.clap` at both 48 kHz and 44.1 kHz host sample rates nulls against `mz render`'s track stems, bus outputs, and master (bit-exact on engine-aligned block sizes over the form, and below `-120 dBFS` across irregular block sizes and summed buses/master).
- Subnormal inputs flush to zero identically to the engine, and host parameter changes (in-block and flushed) glide using the same 20 ms live parameter policy as `mz desk`.

These tests use a local replay harness. They do not establish compatibility with a particular DAW or external plugin.

Loading a preset that changes the available controls or latency during processing requests a host restart. The running layout stays in place until deactivation. A save during that interval returns the accepted preset. Value changes within the same layout and latency can take effect immediately.

#### Check an installed host

Use [the transfer fixture](../crates/muz-clap/tests/fixtures/transfer.mz) for an attended check. From the repository root, create a session and reference files in a fresh directory.

```sh
piece=crates/muz-clap/tests/fixtures/transfer.mz
out=$(mktemp -d)
mz dawproject "$piece" --stems --json -o "$out/transfer.dawproject" > "$out/fidelity.json"
mz render "$piece" --sample-rate 48000 --bit-depth 32 -o "$out/master.wav"
mz stems "$piece" --sample-rate 48000 --bit-depth 32 --buses -o "$out/stems"
```

Record the host version, platform, plugin build, block size and sample rate. Import at 48 kHz. Leave reference tracks muted. Check that the two layers follow the same nine attacks, including the chord at frame 156,000. The tempo changes from 120 to 96 BPM at frame 96,000. The cutoff on `line_trk` moves from 1,800 to 400 Hz there. The report flags `automation.host_smoothed` because live CLAP parameter changes glide. Check the volume expressions and verify that `shadow` and `pad_trk` feed `keys_bus` while `line_trk` feeds master directly.

Export the host’s note timeline, track and bus stems and master from frame zero with the half-second tail. Disable normalization and dither. Compare event offsets, listen to each pair and measure the residual at unity gain. Repeat after saving and reopening the session to test state restoration. Record missing features and audible differences alongside the files. Keep any claim specific to that combination.

---

## 7. Filesystem Layout, Library Resolution, & Environment Variables

### Library Resolution (`use "std/..."` & `use "packs/..."`)

Imports starting with `std/` or `packs/` look up a toolchain copy first:

1. `$MZ_STD_DIR` (checking `<rel>`, `std/<rel>`, and `<rel without std/>` when `$MZ_STD_DIR` points straight at `std/`)
2. Ancestor directories of the running `mz` executable (up to 6 levels)
3. `$XDG_DATA_HOME/mz` (default `~/.local/share/mz`)
4. The copy of `std/` and `packs/*.mz` embedded inside the `mz` binary (extracted once to `$XDG_CACHE_HOME/mz/library/<digest>/`)

The toolchain copy wins; a different project file at the same relative path is reported as `E0370` instead of replacing it. Only when no toolchain copy exists does lookup continue through:

5. The importing file's directory, then the project root
6. Ancestor directories of the project root (up to 8 levels)
7. The working directory and its ancestors (up to 8 levels)

Any other `use` import resolves in this order: the importing file's directory, the project root, the project root's ancestors (up to 8 levels), `$MZ_STD_DIR`, the running `mz` executable's ancestors (up to 6 levels), the working directory and its ancestors (up to 8 levels), and `$XDG_DATA_HOME/mz`.

An installed `mz` binary with no source checkout still compiles pieces that import `std/` or `packs/`. Import cycles are `E0369`. Projects can live anywhere on disk.

### XDG Directories

`muz2` keeps user data, configuration, caches, and runtime sockets outside git repositories:

| Purpose | Path |
| --- | --- |
| Installed sample packs (SFZ & multi-samples) | `$XDG_DATA_HOME/mz/packs/` (`~/.local/share/mz/packs/`) |
| User configuration (`plugins.json`, `vocals.json`, `voices.json`) | `$XDG_CONFIG_HOME/mz/` (`~/.config/mz/`) — `$MZ_PLUGIN_CONFIG` overrides `plugins.json` as the only plugin alias file read |
| Bounded LRU plugin, native string and woodwind `MZSTEM01` cache | `$XDG_CACHE_HOME/mz/stems/` (`~/.cache/mz/stems/`) |
| Shared vocal phrase cache (`builtin/` holds built-in formant previews) | `$XDG_CACHE_HOME/mz/vocals/` (`~/.cache/mz/vocals/`; `$MZ_VOCAL_CACHE_DIR` overrides) |
| Section-render `SnapshotBlob` checkpoints (keyed by prefix digest) | `$XDG_CACHE_HOME/mz/checkpoints/` (`~/.cache/mz/checkpoints/`) |
| Extracted copy of embedded `std/` and `packs/*.mz` | `$XDG_CACHE_HOME/mz/library/<digest>/` |
| Temporary daemon worker capture files (deleted after delivery) | `$XDG_CACHE_HOME/mz/daemon-captures/` |
| Daemon IPC socket, lock file, & meter telemetry shared memory (mode `0700`) | `$XDG_RUNTIME_DIR/mz/` (`daemon.sock`, `daemon.lock`, `telemetry.shm`) |

### Environment Variables

| Variable | Effect |
| --- | --- |
| `MZ_STD_DIR` | Directory searched first for `std/` and `packs/` imports. |
| `MZ_PLUGIN_CONFIG` | Explicit path to the only plugin alias JSON file read (overrides `~/.config/mz/plugins.json`). |
| `MZ_VOCAL_BACKEND` | External vocal backend command, or `builtin` to select the built-in formant voice explicitly. |
| `MZ_VOCAL_CONFIG` | Path to a `vocals.json` backend/voice configuration file (takes priority over piece and XDG files). |
| `MZ_VOCAL_CACHE_DIR` | Override directory for the shared vocal phrase cache. |
| `MZ_VOCAL_CACHE_MAX_BYTES` | Maximum size in bytes of the external vocal phrase cache (default 8 GiB). |
| `MZ_DAEMON` | Path to the `mz-daemon` executable started by `mz desk` and `mz daemon restart` (default: `mz-daemon` next to `mz`, else on `PATH`). |
| `MZ_PROFILE` | Enable profiling output (`1`, `full`, `audition`, or `offline` on `mz render`; `full` or `audition` on `mz desk --check-engine`). Incompatible with `--daemon` (`E0543`). |
| `MZ_LIBRARY` | Colon-separated extra piece-library root directories scanned by `mz desk`. |

- **Live-engine profiling (`MZ_PROFILE=full mz desk <path> --check-engine`):** Plays the piece silently in real time in the default pre-roll seek mode through the desk producer and stereo output ring (`MZ_PROFILE=audition` also warms and compares against an offline reference render). The sink pulls 512 frames per callback at real-time pace during the score and drains any reverb/release tail until the engine stops, while the producer fills the ring only to its normal device depth (plus checkpoint headroom when playing in perfect-seek mode)—so reported `sink_underruns` reflect dropouts that would be heard on a device. Reports per-wave timings, top 20 nodes and device types by compute time, the 40 slowest blocks (`slow_block` with start time in seconds, block duration, and summed per-node compute time), the count of blocks whose summed node time exceeded the block budget (`blocks_with_node_sum_over_budget`; nodes run across threads, so the sum can exceed one block budget harmlessly), live checkpoints held and skipped (`live_checkpoints_held`, `live_checkpoints_skipped`; play-time saves occur only in perfect-seek mode, so both stay `0` during `--check-engine`'s pre-roll run), and a summary line of block percentiles (`mean`/`p50`/`p95`/`p99`/`max`), `overruns`, `sink_underruns`, `missing_frames`, `warm_s`, and `cached_blocks`.
