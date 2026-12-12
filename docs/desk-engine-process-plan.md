# `mz desk` Out-of-Process Live Engine Plan

**Status:** Tabled (not scheduled). Deferred until after the current fix programme lands and the tool has been used before deciding whether to build this.

Per repository documentation rules, remove this file in the commit that finishes the work.

## Problem

During live playback in `mz desk`, external plugins (CLAP/VST3) run inside the desk's own process in `DeskAudioEngine` (`crates/muzdesk/src/engine.rs`, ~3,400 lines). A plugin crash or hang during playback takes down the whole desk.

Offline renders are already isolated: `mz-daemon` runs them in supervised worker processes (`SupervisedWorkerPool` in `crates/muz-workspace/src/worker.rs`), turning a crashed worker into a typed `WorkerFailure` while the daemon keeps running.

## Scope and Isolation Levels

The design follows the split between a UI process, an audio engine process, and optional per-plugin sandbox processes:

1. **Engine out of the desk (this plan).** Run the live engine in its own process. That process opens the audio device (`cpal`) and plays to it directly, so no audio crosses a process boundary. The desk sends commands and edits and receives telemetry. If the engine process dies, the desk stays up, reports it, and can restart the engine and resume from the playhead.
2. **Plugins out of the engine (out of scope).** Run each plugin or group of plugins in its own host process, passing every audio block through shared memory each buffer so one crashed plugin goes silent while playback continues. This is real-time-sensitive work and requires a shared-memory audio transport that neither `muz2` nor its predecessor has. Possible later step only.

## Existing Infrastructure

- **Telemetry:** A fixed-layout 592-byte shared-memory region at `$XDG_RUNTIME_DIR/mz/telemetry.shm` (`ShmTelemetrySnapshot` in `crates/muz-proto/src/lib.rs`, written via `muz_workspace::shm`) carries play state, sample rate, current frame and tick, short periods and missing frames, CPU load and 2 s peak load (`peak_load_permille`), skipped play-time live checkpoints (`skipped_checkpoints`, in perfect-seek mode), per-strip peak levels (64 strips), and master peaks. Today the desk publishes it while its engine runs and the daemon publishes an idle frame otherwise. With an external engine process, the engine becomes the publisher and the desk becomes a reader.
- **Daemon protocol:** `DaemonRequest` / `DaemonResponse` (`DAEMON_PROTOCOL_VERSION`) over `$XDG_RUNTIME_DIR/mz/daemon.sock` already supports `Hello`, transport and edit leases, `Compile` through a long-lived compile session, `Render`, `StageChange` / `ApplyChange`, and `InspectPlugin`. The desk already attaches to the daemon (spawning it if needed) and compiles and applies through it.
- **Supervised workers:** `mz-daemon` already supervises short-lived worker processes via `SupervisedWorkerPool`. The live engine is a long-lived supervised worker of the same kind.

## Work

- **Live-engine worker process:** Move `DeskAudioEngine` into a long-lived worker process supervised by `mz-daemon` (not inside the daemon process itself, so a plugin crash never kills the daemon).
- **Control protocol messages:** Extend the daemon protocol with messages for transport (`play`, `stop`, `seek`, `loop`), swapping in a newly compiled program, and live parameter moves (faders, lens drags). Unix-socket latency of a few milliseconds is acceptable for these.
- **Telemetry handoff:** Publish `ShmTelemetrySnapshot` from the engine process and read it from `mz desk` for meters and playhead state.
- **Hardware MIDI input:** Read hardware MIDI input (`crates/muzdesk/src/midi_input.rs`, ALSA sequencer port) directly in the engine process so live playing does not pick up jitter from a hop through the desk.
- **Plugin state persistence:** Return plugin state from the engine process to support saving.
- **Plugin editor windows:** Today `crates/muz-plugins/src/editor.rs` embeds plugin editors into the desk window via an X11/Wayland parent handle. When hosted in the engine process, open them as floating windows instead (cross-process embedding works on X11 but not practically on Wayland).
- **Crash reporting and recovery:** When the engine process dies, keep the desk running, report that the engine stopped and which job or plugin was running if known, and offer a restart that resumes from the last playhead in telemetry.
- **Silent/headless mode:** Keep the `silent == true` (`NullSink`) path used by `--check-render` and tests working with no audio device so tests can drive the engine process headless.

## Done When

- Killing the engine process (or running a crashing test plugin) during playback leaves `mz desk` running and reporting the failure.
- Restarting the engine from the desk resumes playback from the last playhead.
- Meters and playhead continue updating through shared-memory telemetry.
- Existing headless desk checks pass.
