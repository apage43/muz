# Working on muz2 (`mz`)

These instructions apply to all work in this monorepo. Start with [docs/README.md](docs/README.md) and [docs/architecture.md](docs/architecture.md).

## Repository and Project Boundaries

This repository holds the `mz` compiler, `#![no_std]` real-time engine, DSP kernels, plugin host, deterministic gates, `DAWProject`/`Muz2.clap` interchange, `mz desk` companion UI, `.mz` standard library (`std/`), sample-pack schemas (`packs/`), reusable agent skills (`skills/`), documentation (`docs/`), and standalone examples (`examples/`).

Never add personal compositions, lyrics, external sample binaries, or piece-specific fixtures to this repository. Keep generated media out of git. Downloaded sample-pack assets live under `$XDG_DATA_HOME/mz/packs/` (`~/.local/share/mz/packs/`), user configuration under `$XDG_CONFIG_HOME/mz/` (`~/.config/mz/`), bounded LRU stem/vocal caches under `$XDG_CACHE_HOME/mz/` (`~/.cache/mz/`), and daemon sockets/shared memory under `$XDG_RUNTIME_DIR/mz/`.

## Public Repository Privacy

This repository is public. Never mention any of the following in source, documentation, comments, examples, commit messages, tests, or friction reports:

- Specific commercial reference artists, songs, or albums used as style targets.
- Titles, lyrics, file paths, or details of personal pieces/tracks.
- Private studio persona names or the maintainer's proper name or local username.

Describe real-world performance or arrangement shapes anonymously (for example, "a 24-track band arrangement with a 12,000-region SFZ guitar").

## Live Documentation Only

All documentation in-tip must be live. Stale documentation and completed plans are a liability that trips up both humans and agents. Nothing should remain in the working tree that a current user does not care about or a future implementer does not need. Source control (`git` history) is the archive—even when a plan was implemented, remove it once done rather than leaving historical writeups or retired checklists in-tip. In general, plans, resolved friction reports, and similar transient documents or entries must be removed in the commit that finally retires them.

## Hardware, Audio, Display, and Build Discipline

- **Never open GUI windows or play audio on hardware devices during automated work.** Run headless checks (`--check-render`, offline renders, or private virtual displays) so the user's desktop and audio hardware are never disturbed.
- **Never run `cargo` or tests with `GIT_DIR` set.**
- **Scope Rust builds and tests (`cargo test -p <crate>`).** Avoid compiling unrelated workspace crates during inner-loop work, and clean up temporary worktree build artifacts before finishing.
- **Verification budget:** Scale verification to the change. Use focused synthetic unit/integration tests for engine and language behavior rather than slow encode/decode media loops.

## Nothing Is Frozen

This repository has no external users or downstream consumers. Every crate, trait, type, unit, wire and file format, CLI flag, diagnostic code, and piece of `.mz` syntax is ours to change whenever a better design calls for it. There is no backward-compatibility obligation: do not add deprecation shims, compatibility aliases, or versioned duplicates to protect old behavior. Change the thing in place, update every caller, test, `.mz` file, and doc in the same change, and keep the workspace building and green.

## Architectural Rules

1. **Shared Spine Crates (`muz-types`, `muz-rt`, `muz-proto`):** Cross-crate types, units (`ScoreTick` at `960,000` PPQ, `SongTime`, `Seconds`, `Db`, `Hz`), `DeviceSpec` schemas, the `#![no_std]` `AudioKernel`/`SnapshotBlob` traits, and `muz-proto` wire/event schemas live here and are used across the workspace. They are not frozen: change them when the design needs it, deliberately and with every caller updated in the same change. When several workers share a branch, agree which one changes a given spine type so two workers do not reshape it at once.
2. **`muz-rt` Zero-Allocation Invariant:** `crates/muz-rt` is `#![no_std]` with zero heap allocator (`alloc` is forbidden). Never introduce `std`, heap allocation, string formatting, mutex locking, or spin-waiting on lower-priority threads inside `muz-rt` or real-time audio callbacks.
3. **Prose, Language Surface, & UI Ownership:** All documentation (`docs/`, `README.md`, `skills/*/SKILL.md`), `.mz` standard library and pack modules (`std/`, `packs/`, `examples/`), CLI/diagnostic phrasing, and `mz desk` UI design are owned exclusively by Gemini agents running natively in Antigravity. External systems/DSP workers return typed Rust structs and enums (`GateMetric`, `FidelityIssue`, `SnapshotError`) without authoring user-facing prose or `.mz` library designs.
4. **Composer Friction Protocol:** Before changing language semantics or engine primitives, read [docs/composer-friction.md](docs/composer-friction.md). Prefer small, orthogonal primitives in the core and express musical policies in `std/` or project `.mz` modules. Remove each resolved friction report from [docs/composer-friction.md](docs/composer-friction.md) in the commit that retires it.
