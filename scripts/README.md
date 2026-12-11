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

## Other tools

- [`install-hooks.sh`](install-hooks.sh) — Installs an optional git `pre-push` hook that runs `scripts/check.sh --quick` (`--force` to replace an existing hook, `--remove` to uninstall; skip for one push with `git push --no-verify`).
- [`package_muz2_clap.py`](package_muz2_clap.py) — Builds `cargo build -p muz-clap --lib` (release by default) and packages `Muz2.clap` for Linux (`Muz2.clap`), Windows (`Muz2.clap`), or macOS (`Muz2.clap/` bundle with `Contents/Info.plist` and `Contents/PkgInfo`). Supports `--profile`, `--no-build`, `--cdylib`, `--out`, and `--platform`.
- [`mz_vocal_worker.py`](mz_vocal_worker.py) — SoulX-Singer JSON-stdio singing-voice synthesis worker adapter accepting both `muz2`'s `VocalSynthRequest` (splitting phrases, rendering on GPU with lock serialization, and stitching cached track WAVs under `$XDG_CACHE_HOME/mz/vocals/`) and Protocol v3 phrase-batched requests.
- [`test_mz_vocal_worker.py`](test_mz_vocal_worker.py) — Offline pure-Python unit tests for `scripts/mz_vocal_worker.py` using temporary directories and mocked `torch`/SoulX modules (no GPU, weights, or audio hardware required).
- [`juce_state.py`](juce_state.py) — Byte-exact wrap/unwrap/check utility (`--wrap`, `--unwrap`, `--check`, `--magic {auto,VC2,VstW,sub3}`, `--template`, `--xml`) for JUCE plugin `.state` containers (`VC2!` for OrbitCab, `VstW`, `sub3` for Surge XT, and raw XML).
- [`pianoteq_state.py`](pianoteq_state.py) — Captures, wraps, and verifies Linux Pianoteq 9.2.4 VST3 component `.state` presets using `$MZ_PLUGIN_CONFIG` or `$XDG_CONFIG_HOME/mz/plugins.json` aliases (`--preset`, `--fxp`, `--inspect`, `-o`/`--output`, `--plugin`, `--class`); the plugin frames, loads, and re-saves each state through `mz devices state [--class <id>] [--load <file>] -o <out>`.
