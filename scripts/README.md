# Helper Scripts (`scripts/`)

## Run the checks

Use `scripts/check.sh --quick` on each change. Run the acoustic suite and the full gate on merges that affect the engine, library or examples. A release needs a clean full run. There is no hosted CI.

| Command | Coverage |
|---|---|
| `scripts/check.sh --quick` | Rust formatting, Python tests, Clippy and unit and integration tests for the affected crates and their transitive consumers. Shipped inputs also get a format check. Slower acoustic batteries run here only when their test source changes. |
| `scripts/check.sh --acoustic` | String truth, solo-grade, instrument and [example](../crates/muz-cli/tests/X_cli_examples.rs) tests, including every example's audio checks. |
| `scripts/check.sh` | Rust formatting, workspace Clippy with warnings denied, all-targets build, every workspace test including acoustic checks and doc tests, Python tests and `mz fmt --check std packs examples`. |

Add `--list` to print the commands without running them. Quick mode compares the index, working tree and untracked files with the merge base of `main` and HEAD. On local `main` it uses the upstream branch or `origin/main` to include unpushed commits. When already synchronized it includes the last commit. Without a usable reference it includes all files. Set `CHECK_BASE` to choose another comparison ref, for example `CHECK_BASE=HEAD~3 scripts/check.sh --quick --list`.

The examples suite checks every standard library and pack module, example directory and individual part with `mz check --no-daemon --json`. The command must succeed, return a valid report and produce no unexpected warnings or errors on either stream. The documentation harness checks complete `mz` blocks in the root README and `docs/*.md`.

Each run uses private XDG directories for runtime, cache, config and data. Set `CARGO_TARGET_DIR` to choose build storage. Optional controls include `CARGO_BUILD_JOBS`, `CARGO_PROFILE_DEV_DEBUG` and `CHECK_NICE`.

## Measure a session

On Linux, use the commands below from the repository root. Give each report a new path. The long run needs several GiB of available memory. Stop other builds and heavy jobs first. No audio device, external plugin installation or daemon is needed.

```sh
python3 scripts/measure.py /tmp/before.json
python3 scripts/measure.py /tmp/after.json --compare /tmp/before.json
python3 scripts/measure.py /tmp/smoke.json --fixture 8 --mode edits --runs 1
```

The [fixture generator](../crates/muz-render/examples/session_cost/fixture.rs) writes a score and a deterministic mono sample in a temporary directory. The first two tracks share a part. One drives a shaped oscillator through the test host's 64-frame delay plugin, the other a sampler. The third track drives a physical violin. The 8-, 24- and 48-track arrangements accelerate over their last two bars. The long fixture holds 120 bars at 120 BPM with 48 tracks. Its master rule needs four minutes at 48 kHz. The `generated` fixture is the 8-track one plus phrases that functions build and check note by note, so its edits measure expression evaluation. Track captures alone cost 4,423,680,000 bytes when all stems are kept.

- **Edits** change one comment, late note, patch table or global tempo. Each warm compile starts with the base score in a new session. The cold compile uses the edited file and an empty session. Both see the OS file cache. Each pair must agree on parts, topology, warning locations and order, assertions and per-node event digests. Source bytes count successful text reads including repeats. Load time covers discovery and reads. Parse time includes both loader scans and changed files in the query database. Analysis includes scopes and dependencies. Evaluation includes module bindings and spine construction (`bindings_ms`), part lowering and deferred bindings (`parts_ms`), and assertions. Routing includes device and check binding. Thread startup and memo management remain in the overall compile time. Preparation includes performance lowering, scheduling and coverage as well as host and graph initialization. Track realization time (`realization_ms`) is included in performance time. To verify the actual masters separately, run `cargo run --locked -p muz-render --features testing --example session_cost -- 8 verify-edits` and repeat with `24`, `48`, `long` and `generated`. This also compares exact stereo PCM hashes of the full warm and cold renders, with checkpoints and stem caching disabled. Keep those runs separate from timing.
- **Live** drives the actual live graph in 256-frame blocks with track and bus meters. The timer covers each block call. It excludes setup, sleeping and hardware. Each run records block percentiles, maximum and misses of the 5.33 ms deadline. A miss is a measured overrun in this workload, not proof of an audible dropout.
- **Capture** streams a master-only check. It reports the capacity of retained master and stem buffers separately from the process high-water mark (Linux VmHWM). Checkpoints and stem caching are off. The render timer excludes the time spent in the analysis sink. The check timer includes meter setup, updates during rendering and the final report. Peak KiB takes the highest of the three readings. Compare preparation, render and final peak KiB to see what the graph and plugin host already allocated before the first sample. Each workload repetition starts a new process. All edit pairs in that repetition share its high-water mark.

The driver uses the workspace dev profile. Keep build flags, machine settings and available cores fixed across comparisons. It records 20 edit runs and five of each audio workload by default. Percentiles use nearest rank, so p95 over five runs is the maximum. Session results include the individual observations. Review a cost when its new p95 exceeds the reference p95 by more than twice the observed p50-to-p95 gap. This is a review threshold, not a platform guarantee. Compare the same revision twice before attributing small changes to an optimization. Telemetry and frame counts must reproduce exactly. See the report's `review` field for changes.

## Other tools

- [`install-hooks.sh`](install-hooks.sh) — Installs an optional git `pre-push` hook that runs `scripts/check.sh --quick` (`--force` to replace an existing hook, `--remove` to uninstall; skip for one push with `git push --no-verify`).
- [`package_muz2_clap.py`](package_muz2_clap.py) — Builds `cargo build -p muz-clap --lib` (release by default) and packages `Muz2.clap` for Linux (`Muz2.clap`), Windows (`Muz2.clap`), or macOS (`Muz2.clap/` bundle with `Contents/Info.plist` and `Contents/PkgInfo`). Supports `--profile`, `--no-build`, `--cdylib`, `--out`, and `--platform`.
- [`mz_vocal_worker.py`](mz_vocal_worker.py) — SoulX-Singer JSON-stdio singing-voice synthesis worker adapter accepting both `muz2`'s `VocalSynthRequest` (splitting phrases, rendering on GPU with lock serialization, and stitching cached track WAVs under `$XDG_CACHE_HOME/mz/vocals/`) and Protocol v3 phrase-batched requests.
- [`test_mz_vocal_worker.py`](test_mz_vocal_worker.py) — Offline pure-Python unit tests for `scripts/mz_vocal_worker.py` using temporary directories and mocked `torch`/SoulX modules (no GPU, weights, or audio hardware required).
- [`juce_state.py`](juce_state.py) — Byte-exact wrap/unwrap/check utility (`--wrap`, `--unwrap`, `--check`, `--magic {auto,VC2,VstW,sub3}`, `--template`, `--xml`) for JUCE plugin `.state` containers (`VC2!` for OrbitCab, `VstW`, `sub3` for Surge XT, and raw XML).
- [`pianoteq_state.py`](pianoteq_state.py) — Captures, wraps, and verifies Linux Pianoteq 9.2.4 VST3 component `.state` presets using `$MZ_PLUGIN_CONFIG` or `$XDG_CONFIG_HOME/mz/plugins.json` aliases (`--preset`, `--fxp`, `--inspect`, `-o`/`--output`, `--plugin`, `--class`); the plugin frames, loads, and re-saves each state through `mz devices state [--class <id>] [--load <file>] -o <out>`.

## Measure playback deadlines

Run the two ignored timing probes alone, with the same build profile on each run. Let compilation finish before measuring.

```sh
cargo test --locked -p muzdesk -p muz-clap --lib --no-run
cargo test --locked -p muzdesk -p muz-clap --lib -- deadlines --ignored --test-threads=1 --nocapture
```

The paced silent sink requests 480 frames at 48 kHz. Compare callback and wake times against 10 ms and producer blocks against 256 / 48,000 seconds. Read the cumulative short-period and missing-frame counters after each transport change. A fast callback can still receive an empty ring. The synthetic CLAP host exercises four block sizes separately. Report the sample count with each percentile. With only 32 MIDI gestures p99.9 is the largest observation.

For a device qualification, record the device, backend, actual buffer size and rate, graph, transport actions, scheduling and background load. Repeat reloads, seeks, loops and live input while watching shortages. The automated probes cannot measure driver deadlines or input-to-speaker latency.
