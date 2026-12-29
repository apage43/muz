# Architecture · what an edit or recording means

**Source → score → performance → signal graph → output.** A `.mz` file or spine directory is the composition, not an export or a cache entry. The command line and Desk use the same language and sound model. A headless compile needs neither an audio device nor a GUI. The executable embeds the offline manual and fallback modules.

## One passage, three clocks

1. Loading resolves entry points, imports, library copies and assets. `bmz eval PATH --json` shows `membership`, dependencies and assumed routes. The revision binds an edit to loaded source, not just the file shown in the editor.
2. The conductor places bars, pickups, tempo segments, chords, occurrences and local overrides on a 960,000-tick quarter. Ranges are half-open. Integrated tempo maps ticks to seconds. `timeline` gives both; don't accumulate rounded beat durations.
3. Written parts become generic performances, then instrument-specific versions where required. A chord may share a written onset but have separate played attacks, releases, slide targets and voice assignments. Resolve `track_performances` through `target_performances` or the matching `performed` name. `bmz trace` connects a selected event to origin and placement.
4. Routing and device bindings define the render plan. `eval --events --json` projects the pre-device event schedule to a chosen rate and block size. An event trace describes intent, not the audio emitted by a plugin. Audio also depends on processor state, latency, samples, tails, external voices and the chosen output tap.

## Live versus rendered

Desk uses a playback worker and buffered output. Requested, prepared and actually consumed frames can differ. A missing frame is a playback problem, not silence authored in the score. Seeking with a short pre-roll restores controls and notes but can lose earlier effects. Exact export restores compatible saved state or replays history. An explicit export preview is neither a listening receipt nor gate evidence.

In **Mix**, press **F** to freeze a strip or release its current freeze; **Shift+F** replaces it. The status bar shows progress while you work. Use **Cancel freeze** from any view or **Esc** in Mix. A replacement leaves the previous recording in use until the new one is ready. Changing an input to the cut invalidates the pending result; its own level, pan, mute and solo stay live.

A freeze replaces a captured cut; its exposed strip controls remain live. A bounce is a particular recording, not a promise that the graph still sounds that way. Moving source, changing assets or updating a plugin can invalidate reuse. An exact replay of captured samples does not establish that a new invocation of an opaque processor will reproduce them. Preserve receipts with audio and read `exactness`, `repeatability`, `input_coverage`, `fallback`, `warnings` and `files` before claiming equivalence.

## What is durable

The local project store `.bmz/` holds review history, staged proposals, private listening keys and publication recovery records. Notes and requests are additive; neither is an edit. Staging produces an addressable proposal based on a snapshot. Applying checks the exact proposed source, impact, ownership and reviewed recording. A conflict stays open for review. Use `changes list --all` and `changes preview`; never repair a conflict by editing the store. Cache files are not an editable score or a substitute for backups.

Moving a piece doesn’t change its source revision just because the path to a stock `std/` or `packs/` module changed. The installed copy must match the built-in module byte for byte. Local dependencies, overrides and changed libraries still count. Older approvals keep their original revision: if it differs, review again rather than rewriting history.

A project supervisor arbitrates transport and editing independently. Read-only work does not grant either lease. Reuse the same operation ID only to retry the identical mutation. Standalone mode does not bypass a running owner's fence. After a crash, check status and reopen before submitting another change.

Desk keeps the `bmz` executable it opened with for Bounce, comparisons and other background jobs. Rebuilding the pair in place won’t switch a running window to a new renderer. Close the old windows and open the new Desk. In automatic mode it can replace an idle supervisor from the same installation. For older versions that require confirmation, close all project clients before choosing **Restart this project** and don’t reconnect during the restart. For a different installation, protocol or `BMZ_DAEMON` override, check `bmz daemon status` and restart the intended supervisor explicitly. If Desk reports a missing or incompatible worker, restore `bmz` and `bmz-desk` from the same installation, then restart Desk.

## Trust and delivery

`bmz` locates its Desk and host companions in the installation. Device inspection, playback and rendering can execute third-party code. Worker boundaries reduce the effect of crashes, not the authority of untrusted code. Inspect unfamiliar projects with `check --inventory` before allowing external execution. Keep credentials, prompts, plugin state, library paths, identifiable event reports and unredacted recordings private.

DAWProject describes editable performance and routing with per-item fidelity. A bus receiving a post-fader send is an effect return, even if another track routes directly to it. Other buses stay submixes. Some hosts ignore sends to the master. Check the destination instrument’s pitch-wheel range against the score: a normal bend uses two semitones in each direction unless the external instrument specifies another range. MIDI does not describe the mixer.

Check the receiving DAW after opening and after saving/reopening. Compare the optional muted stems **instead of** their source tracks, one at a time. Neither an export report nor a successful plugin scan is an attended listening test.
