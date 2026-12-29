# Architecture · what an edit or recording means

**Source → score → performance → signal graph → output.** A `.mz` file or spine directory is the composition, not an export or a cache entry. The command line and Desk use the same language and sound model. A headless compile needs neither an audio device nor a GUI. The executable embeds the offline manual and fallback modules.

## One passage, three clocks

1. Loading resolves entry points, imports, library copies and assets. `bmz eval PATH --json` shows `membership`, dependencies and assumed routes. The revision binds an edit to loaded source, not just the file shown in the editor.
2. The conductor places bars, pickups, tempo segments, chords, occurrences and local overrides on a 960,000-tick quarter. Ranges are half-open. Integrated tempo maps ticks to seconds. `timeline` gives both; don't accumulate rounded beat durations.
3. Written parts become generic performances, then instrument-specific versions where required. A chord may share a written onset but have separate played attacks, releases, slide targets and voice assignments. Resolve `track_performances` through `target_performances` or the matching `performed` name. `bmz trace` connects a selected event to origin and placement.
4. Routing and device bindings define the render plan. `eval --events --json` projects the pre-device event schedule to a chosen rate and block size. An event trace describes intent, not the audio emitted by a plugin. Audio also depends on processor state, latency, samples, tails, external voices and the chosen output tap.

## Live versus rendered

Desk uses a playback worker and buffered output. Requested, prepared and actually consumed frames can differ. A missing frame is a playback problem, not silence authored in the score.

A fresh live seek starts on the selected frame, including at a loop boundary. Desk restores held notes, controller values and automation there, not the earlier audio in instruments and effects. Loading hosted plug-ins, compensating for latency and filling the output buffer can still delay the first sound.

Bounces, review comparisons and default `bmz render` ranges use exact history: they restore compatible state or replay the necessary audio. Seeking within a recording plays its saved samples. An explicit `--preview` render uses a short pre-roll instead and is neither a listening receipt nor gate evidence.

In **Mix**, press **F** to freeze a strip or release its current freeze; **Shift+F** replaces it. The status bar shows progress while you work. Use **Cancel freeze** from any view or **Esc** in Mix. A replacement leaves the previous recording in use until the new one is ready. Changing an input to the cut invalidates the pending result; its own level, pan, mute and solo stay live.

A freeze replaces a captured cut; its exposed strip controls remain live. A bounce is a particular recording, not a promise that the graph still sounds that way. Moving source, changing assets or updating a plugin can invalidate reuse. An exact replay of captured samples does not establish that a new invocation of an opaque processor will reproduce them. Preserve receipts with audio and read `exactness`, `repeatability`, `input_coverage`, `fallback`, `warnings` and `files` before claiming equivalence.

## What is durable

The local project store `.bmz/` holds review history, staged proposals, private listening keys and publication recovery records. Notes and requests are additive; neither is an edit. Staging produces an addressable proposal based on a snapshot. Applying checks the exact proposed source, impact, ownership and reviewed recording. A conflict stays open for review. Use `changes list --all` and `changes preview`; never repair a conflict by editing the store. Cache files are not an editable score or a substitute for backups.

Moving a piece doesn’t change its source revision just because the path to a stock `std/` or `packs/` module changed. The installed copy must match the built-in module byte for byte. Local dependencies, overrides and changed libraries still count. Older approvals keep their original revision: if it differs, review again rather than rewriting history.

A project supervisor arbitrates transport and editing independently. Read-only work does not grant either lease. Reuse the same operation ID only to retry the identical mutation. Standalone mode does not bypass a running owner's fence. After a crash, check status and reopen before submitting another change.

Desk keeps the `bmz` executable it opened with for Bounce, comparisons and other background jobs. Rebuilding the pair in place won’t switch a running window to a new renderer. Close the old windows and open the new Desk. In automatic mode it can replace an idle supervisor from the same installation. For older versions that require confirmation, close all project clients before choosing **Restart this project** and don’t reconnect during the restart. For a different installation, protocol or `BMZ_DAEMON` override, check `bmz daemon status` and restart the intended supervisor explicitly. If Desk reports a missing or incompatible worker, restore `bmz` and `bmz-desk` from the same installation, then restart Desk.

## Trust and delivery

`bmz` locates its Desk and host companions in the installation. Device inspection, playback and rendering can execute third-party code. Worker boundaries reduce the effect of crashes, not the authority of untrusted code. Inspect unfamiliar projects with `check --inventory` before allowing external execution. Keep credentials, prompts, plugin state, library paths, identifiable event reports and unredacted recordings private.

DAWProject describes editable performance and routing with per-item fidelity. A bus receiving a send is an effect return, even if another track routes directly to it. Other buses stay submixes. Some hosts ignore sends to the master. A sidechain is not a mix send: use the receiving track’s comment and project notes to reconnect each detector input and set its level. Check pre-fader taps and send automation in your host.

For in-range automation, the exported BMZ device and its knob start at the value at beat zero. If the lane starts later, the original setting stays in effect until then. When a CLAP host indicates a playing lane, the plug-in keeps that starting value for rewind to zero and project recall instead of saving the last point played. Overriding the lane returns control to the knob. Hosts without this indication can recall the last value until the first automation event arrives. Check timing and smoothing in the destination DAW.

Check the destination instrument’s pitch-wheel range: a normal bend uses two semitones in each direction unless the external instrument specifies another range. MIDI does not describe the mixer. A score that writes pitch sensitivity with RPN 0 can change how the exported bends sound. For a hosted instrument with an identified class, DAWProject can approximate keyswitches with short notes or holds. Verify the selected articulation, especially at simultaneous attacks. Missing state or a collision with played notes can prevent this conversion.

Include a saved preset for external devices. A class ID alone can leave the notes editable but silent: Bitwig 6.0.11 omitted both CLAP instruments in a test without presets. `device.external_state_absent` warns about this, and `--strict` refuses the handoff. A missing or invalid file that the score explicitly requests is reported as dropped instead.

Check the receiving DAW after opening and after saving/reopening. Compare the optional muted stems **instead of** their source tracks, one at a time. Neither an export report nor a successful plugin scan is an attended listening test.

### Recovering an older Muz2 DAWProject

Prefer a fresh export from the score. For an archive containing raw MZDS v1 built-ins, run `python3 tools/recover_dawproject.py old.dawproject -o new.dawproject --bmz build/bmz --plugin build/BMZ.clap` from the checkout. The destination must not exist. This runs the supplied BMZ plug-in to validate and re-save the old states. Install the matching BMZ plug-in in the DAW before opening the copy.

The v1 format did not store a patch’s complete parameter definitions. Recovery stops on such a patch unless you use `--keep-patches`. That makes a **partial copy**: unresolved patches still reference Muz2 and may be silent. Retain the original archive and host environment. Check automation and listen again after saving and reopening, especially if the mix uses compression. Restoring the controls does not restore an earlier DSP implementation.
