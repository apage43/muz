# BMZ · A source-first studio in Blood

**Proposal for a ground-up replacement for muz2.** [Write a piece](#write-a-piece) · [Review a mix decision](#try-the-two-track-piece) · [Desk design study](desk.html) · [Surface and acceptance matrix](SURFACE.md)

**Build the studio around a selected passage.** Point at a sound, find what made it, try a change, compare it at equal loudness, and keep it as a small, readable source edit. A person at the keyboard and an agent at a shell should be able to take turns at any step. Neither should have to reconstruct what the other heard.

My recommendation is **Blood for the implementation, `.mz` for the music, Linux first, native Desk from the first slice**. Ship under `bmz` beside `mz` until the replacement earns the cutover. Keep the musical and studio capabilities, not the 19-crate organization, the old window layout, the cache formats or the Rust runtime. Use the Rust executable as a reference in development, never as a component of BMZ.

### Write a piece

Linux x86-64: `make` builds the CLI and isolated CLAP/VST3 host; `make studio` adds native Desk, playback and plugin editors. The first build fetches pinned Blood 0.0.23 dependencies, CLAP headers and Steinberg VST3 interfaces. Use Clang/Clang++, Make, Python 3, curl, tar and unzip, plus LLVM with C headers and shared library, OpenSSL 3 and WavPack development files. Studio also needs development files for X11, PulseAudio, ALSA and PipeWire 0.3 with SPA; run Desk in a graphical session with a GPU driver. The headless tools do not link the window or audio-device libraries, but third-party plugins can require them. `make check` also uses GNU binutils and LLVM tools. Nothing is installed system-wide.

```sh
make studio
export PATH="$PWD/build:$PATH"
bmz desk --library --root examples
```

**Library** scans folders in the background. Without an explicit score, Desk highlights a recent piece but doesn’t load it or connect to its project session. **Enter** opens the highlighted score. **/** filters folders, **Alt+Up/Down** steps between roots, and **Ctrl+K** searches across folders and archives. **Ctrl+O** accepts a path. Returning to the open score won’t reload it; use **Reopen** to read it again from disk.

**Go to** (**Ctrl+P** or click the clock) searches the current score. Try `bar 17`, a section name and occurrence, `track flute`, `bus air` or a patch name. A bare number jumps to that bar; zero means the pickup, if present. Use **Up/Down** to select, **Enter** to go or **Esc** to go back. A section or bar seeks; a track or mixer selection doesn’t. A strip opens in Mix, a track in Arrange. View results show their shortcuts.

**Ctrl+N** opens a blank form. Choose a new `.mz` path, part, length, meter and tempo. In **6 Keys**, play the white keys with **A S D F** and the black keys with **W E**. **Z/X** change octave, **Tab** sustains, **F8** silences held notes. **Ctrl+I** changes layout. Capture works with playback stopped. Drag across the attacks to keep, replay with **Ctrl+R**, and use **Ctrl+Enter** to move the selection to Sketch. **Ctrl+Z** there returns the notes to Keys.

To play against the editable roll, open **5 Sketch → + Keys** or press **Ctrl+Shift+K** in Sketch or Keys. **Ctrl+E** arms or disarms the keyboard. While docked, **Ctrl+Shift+Enter** transfers captured notes; **Ctrl+Enter** still stages the roll. Disarm to use ordinary letter shortcuts.

Keys uses the selected instrument, its effects and its route. Overlapping keys on the same track and mix share voices and effects; releasing a preview doesn't release the same pitch held on the keyboard. A missing device is reported, not replaced with a different instrument. During live playback, a static, single `fx.limiter` on an eligible master can limit the score and live keys together. Other graphs mix the processed audition alongside playback. Live keys aren’t written into a score render.

In **5 Sketch**, draw, move or resize notes. Choose a whole part, section occurrence or whole-bar loop. **G** cycles grids, **H** cycles guides, **Alt** bypasses snapping. With Keys disarmed, **Tab/Shift+Tab** select notes, the arrows move them, **Shift+Left/Right** resize and **Shift+Up/Down** adjust velocity. **Esc** frees the cursor; **I** inserts there. Use **Ctrl+Up/Down** for tracks. **Ctrl+Enter** stages a rewrite for **4 Review**. Read the diff, optionally attach a note, then save. Changing the draft after staging requires another review. Nothing is written on first creation. **Library → Split into parts** checks the performance before publishing a new directory and leaves the standalone file intact.

**Shift-drag** the Sketch ruler to zoom without changing the rewrite scope. Incoming notes are protected until you choose **Ring** (**Alt+R**) to let them finish or **Trim** (**Alt+B**) to cut them at the boundary. Select the same option again to restore protection. If only the gate crosses the boundary, there’s no written note to trim: choose Ring or include the earlier attack.

**Ctrl+backtick** switches back to the previous score. Use **Ctrl+1** through **Ctrl+9** while the keyboard is armed, **Ctrl+0** for Vocals. Unpublished Sketch buffers and captures stay with their target and revision in the running window, not on disk. A failed open shows source evidence without replacing the playing score. Use **2 Source** for written notes, call sites, imported modules and pending diffs.

Switching between versions or parts of the same project with compatible bars and sections carries the cue and loop across. Unrelated projects and incompatible forms start paused with a fresh range. Returning to a piece restores its own unsaved work, not the other piece’s selection.

Use **Collapse all** (**Alt+Left**) and **Expand all** (**Alt+Right**) for Library folders, Arrange bus groups and Patch banks. Library filters have temporary folds; clear the filter to return to your folders as you left them.

```sh
bmz check examples/polyrhythm_etude --json
bmz eval examples/polyrhythm_etude/lead.mz --json
bmz eval examples/polyrhythm_etude --events --json --frames 24000:48000 --sample-rate 48000 --block-size 256
bmz eval std/selftest.mz 'span(_empty_bar)'
bmz fmt --check path/to/score.mz
bmz tokens < path/to/score.mz
```

`make test-writing` checks the public scores, isolated parts, editable modules and packs using a detached CLI. `make test-language` covers the language, plans and editing models. `make test-sound` exercises native synthesis, sampling, processing and the mixer. `make test-record` checks the audio and measurements from a detached CLI. None needs a running sound server.

To compare a local collection without writing to it, run `python3 tools/check-projects.py build/bmz /path/to/scores --reference /path/to/mz` (Linux, Bubblewrap). It checks each `.mz` file and its containing directory separately, including revisions. It skips inputs the reference cannot compile and reports counts without titles or paths. Omit `--reference` to flag all rejected inputs and failed gates. The sandbox has no personal configuration or network. Pass `--packs /path/to/packs` to make an existing sample vault available read-only. Missing samples and external engines are **Unverified**, not evidence of a playable mix; a corrupt recording fails the device check.

`eval --events --json` lists the gestures delivered to each device before synthesis or plugin translation. Each row gives the absolute frame, offset in the block and typed gesture. A range includes the first frame but excludes the last. Starting inside a note or ramp restores the active controls and remaining motion before the events on that frame; this does not restore audio tails. Omit `--frames` for the full schedule. No plugin or singer is launched. A nonempty `unsupported` list means the trace is incomplete.

If a score has parts but no declared tracks, playback and export give each part a `synth.studio` track into master at −3 dB. Ordinary `eval` still lists only the authored tracks. Declaring even one track disables automatic instruments.

Use a Rust CLI and test oracles built **from the same checkout**. On Linux with Bubblewrap and NumPy, run the public block-boundary, seek, routing, hosted MIDI and deterministic audio checks with:

```sh
refs=$(mktemp -d)
tools/build-reference-events /path/to/muz2 "$refs/events"
make test-compat MZ=/path/to/mz MZ_EVENTS="$refs/events/reference-events"
```

For a read-only collection pass, compare written notes and performances, then exact ordered pre-plugin events. The audio checks compare stereo masters at the original frame indices and levels. The `pcm` report separates bit-identical windows from matches within numerical tolerances. Long lead-ins use matched cold previews, reported separately. Both the starting frame and the pre-roll origin must agree.

```sh
python3 tools/check-events.py build/bmz /path/to/scores --reference /path/to/mz
python3 tools/check-schedule.py build/bmz /path/to/scores --reference "$refs/events/reference-events"
tools/build-reference-audio /path/to/muz2 "$refs/audio"
python3 tools/check-corpus-audio.py build/bmz /path/to/scores --reference "$refs/audio/reference-audio" --onset --frames 96000 --failures
python3 tools/check-corpus-audio.py build/bmz /path/to/scores --reference "$refs/audio/reference-audio" --busy --frames 96000 --failures
python3 tools/check-corpus-audio.py build/bmz /path/to/scores --reference "$refs/audio/reference-audio" --release --frames 96000 --failures
```

The audio check skips vocal sessions by default. Add `--builtin-vocals` to compare the two built-in formant voices instead of a configured singer. The built-in voice works without a prompt recording or model files; an external singer still needs its declared assets. Projects with external plugins still get event comparisons only.

`--onset` retries silent openings at the first scheduled attack. `--busy` uses the span with the most note-ons in the reference, favoring the middle on ties. `--release` checks held notes, their final note-off and the decay inside the form. Run them separately. Use `--packs /path/to/packs` for an existing read-only sample vault; missing assets, unsupported devices and silent windows never count as audible matches.

### Try the two-track piece

```sh
make studio
export PATH="$PWD/build:$PATH"
piece=$(mktemp -d)
cp examples/decision/*.mz "$piece/"
cd "$piece"
bmz desk . --patch
```

On the patch, press **Right** to follow `tone` to a filter, **Enter** to see its expression, and **Esc** to return. **G** switches between graph and list, **/** searches, **U/J** isolate inputs or consumers and **I** shows details. Use **,** and **.** for other instances of this definition; **Tab** visits other patches, including definitions with no callers. The inspector is read-only. It shows authored values, not a probe of the playing audio. Devices without a patch body expose their interface only.

In **2 Source**, choose Piece or Modules. The file panel names the selected device. **Tab** and **Shift+Tab** reveal the next or previous call or unused definition in that file. Click its line number to reveal it, then **P** to inspect that instance. **Esc** returns to the same source selection.

**Esc** leaves the inspector. **1** opens Arrange, **T** traces a note and **[** and **]** switch occurrences. In **3 Mix**, select a strip with **Up/Down**. On this piece, start on Reed and move down twice to Air. **K** opens its chain, **P** inspects the selected device and **T** opens its source. **X** returns to strips, **G** follows routing, **I** lists routes and **D** ranks devices by cost. **F** freezes or unfreezes the cut; **Shift+F** refreshes it. Watch progress at the bottom while you work. Use **Cancel freeze** or **Esc** in Mix to keep the previous cut. The cut’s gain, pan, mute and solo stay live. Unfreeze to edit captured inputs.

Click a strip meter or press **N** in Mix to trace the sound at the playhead. Rests and buses lead to a declaration rather than a guessed note. Click a note line in Source to select what it produced. For a line shared by multiple notes, click again or press **N** to step through them.

In the patch inspector, **Backspace** retraces a connection. **Esc** returns to the caller. In **Vocals** (**Ctrl+0**), **N / Shift+N** step between syllables and **T** opens the source. When a singer is unavailable, use the written timing rather than assuming a recording was made.

Use the wheel to browse **Strips**, **Flow list** or **Devices** without changing the selection. In **Mix → Graph**, scroll over a column or use its up/down buttons to browse other strips while the highlighted route to Master stays pinned. Click a strip to follow its path, or **Chain** for its devices. On wide windows, toggle **Side panel** for the device list.

In **Mix**, press **Enter** on a strip for its chain and **Backspace** to return. **Left/Right** steps through controls, **Up/Down** through devices, **−/=** adjusts the focused control. In Strips, **,/.** adjust pan and **0** centers it. **M** toggles mute and **Alt+S** toggles solo. **Shift+L** or **Hear live** leaves a recording for the live mix. The output label shows the source confirmed by the device, not just the mode selected in Record. Click the output or status line for details in **Health**.

In **Arrange** or **Mix**, click **M** to mute (rose) or **S** to solo (amber). Click again to release. Multiple solos play together. A switch in Auto moves playback off a recorded take and onto the live mix. An explicitly selected recording stays unchanged, even when stopped or seeking. Choose **8 Record → Live** to hear your changes, or **Auto** to follow matching takes. Leave a pinned recording before using **Compare** so the comparison loop cannot replace its cue.

Drag the **BMZ title or blank space beside it** to move the window. Desk opens at the beginning with Loop off. **Play** or **Space** plays once through the last note and its release, then stops; press it again there to replay. During a release the cursor stays at the right edge. **Home** or the start button returns to the beginning. **First note** skips a long lead-in.

Live playback seeks instantly to the chosen frame. At a new cue or loop restart, Desk picks up held notes, controllers and automation without rendering the preceding bars. A sustained note can attack again, and an echo from the previous bar can disappear. To judge the transition, play through it or bounce the passage in **8 Record**. Bounces, review comparisons and normal exports use exact history.

Hosted plug-ins can still take time to load and report their latency. Desk shows elapsed time and the current work as it prepares patches and routes, compensates for latency, fills the buffer and starts output. **Space** cancels. On light scores, playback starts with about 40 ms of audio ready. Desk measures how fast the graph runs and prepares more audio ahead for demanding passages, up to four seconds under sustained load. This buffer covers upcoming audio, not the bars before the cue. **9 Health** shows the current lead and the share of real time used by DSP. If the producer falls behind, **Refilling** holds the playhead, builds a reserve of up to two seconds, then continues at the next frame. For uninterrupted listening on pieces that run slower than real time, render a take in **8 Record**.

**Pause**, **Stop**, **Home** and replay at the end reuse prepared audio when it covers the cue. In whole-piece playback the same renderer can continue after a buffered prefix. If you enter a loop partway through, you can restart from that cue or, once a full pass is ready, from the loop start without preparing it again. Other loop positions require a fresh seek. Changing the score, sound, mix or loop bounds invalidates the prepared performance. Closing the piece releases it.

Desk playback, recordings and review passages support up to **ten minutes including release**. Seeking near the end does not shorten the selected passage. For a longer piece, choose a shorter loop or named section, or use `bmz render` for a full export. An arbitrary frame range can be exported but cannot approve a change.

In **Arrange**, click a section to seek to it. **Loop** or **B** repeats the current section; turn it off to continue from the playhead to the end. Double-click or **Shift-click** a section to loop it directly, or drag the ruler to loop a range. Reprises share a tint. The number at the right of a wide section is its first bar. The map shows the whole piece even while zoomed: blue brackets mark the visible range, mint shows the loop, and the amber line follows playback. The arrows beside the section name step through the form, shifting the loop if one is active.

Scroll over track names or notes to browse tracks, press **Ctrl+Page Up/Down**, or drag the scrollbar on the right. This doesn’t select a track or seek. **Z** reveals the selected track and event. **Shift+Up/Down** changes row height; **Shift+R** resets it. Use **Shift+wheel** or the horizontal scrollbar to pan in time and **Ctrl/Cmd+wheel** to zoom around the pointer.

Open **Group by** (**Ctrl+G**) and check fields in nesting order. **Bus → Type** puts instrument families inside each bus. Move Type earlier with **‹** for the reverse view. You can also group by instrument, part, source file, first section, pitch register, name prefix and automation. **Bus** alone leaves direct-to-master tracks loose. **Clear rules** removes the automatic hierarchy, not your pins or percussion setting.

Use **Sort by** (**Alt+S**) independently. For example, sort by first note, then by track name. Click **Asc** or **Desc** to reverse an individual sort. Folders follow their first member and ties keep score order. **Score order** clears the sort. In either menu use the arrows to move, **Space** to toggle, **Shift+Up** to promote, **R** to reverse a sort, **0** to reset and **Esc** to close.

**Collect percussion** gathers drums, cymbals and hand percussion across buses, even without grouping rules. **Edit groups** (**Shift+G**) lets you name a group, move the selected track to an existing top-level folder, or **Keep loose**. **Automatic** removes that track’s override. These choices, sorting and folds are saved locally per piece, not in the score or mixer.

Click a folder heading to fold that level. **G** toggles the nearest folder; **Alt+Left** collapses all groups and **Alt+Right** expands them. Click a stripe in a folded row to reveal that track. **Mute bus** and **Solo bus** control an entire bus. **Mute tracks** and **Solo tracks** affect only the listed tracks. **M** and **J** target the folded group or the individual track when expanded.

Pitch rises up the lane. Curved notes show bends, slides and vibrato; thickness and brightness follow expression. **D** opens Curves. See velocity, automation, MIDI controllers and note expression together. **Only** isolates one lane; **All** restores the stack. **Shift+D** toggles between them. **E** steps through the selected track’s channels. Scroll the separate bus lanes or press **Shift+E** to step through them. **5 Sketch** keeps the performed shapes visible while you select, move and resize notes.

Click a strip meter in **3 Mix** or press **N** to trace what was sounding at that frame. In Source, **Shift+Left/Right** steps through simultaneous tones. Click a source line, then use **N** or **Shift+N** to cycle the notes that came from it. **M** pins the current meter position again.

**Space** starts or pauses playback. While **Preparing** is visible you can navigate, change the loop or press **Space** again to cancel. On the Reed strip, press **=** six times for +3 dB, then **S** to review a local edit or **L** to review the shared binding. Check the affected controls before staging. **V** discards live adjustments instead. In **4 Review**, press **C** to hear the staged passage; once it starts, **C** switches to the saved one. After both have played through an audible output, **Shift+A** approves the level change across the whole piece, not just this passage. **O** reopens. Staging alone never changes the score.

Playback defaults to PulseAudio. Choose `BMZ_OUTPUT=pipewire` or `BMZ_OUTPUT=alsa` for native output, `bmz desk . --midi-in` for a MIDI input port, or specify its source. `--silent` uses a paced null sink. Silent, image and engine checks reject hardware MIDI and never count as listening. After output loss, **Ctrl+R** resets the engine; press **Space** when ready. Held keys and blind trials are not replayed. The project’s `.bmz/` holds drafts, listening keys and recovery records. Overwritten files remain named under `.bmz/journal/before-<revision>-<entry>` so a late editor save is recoverable.

To check playback without opening a window or audio device, run `BMZ_PROFILE=play bmz desk . --check-engine --period 480 --json` (or `512`). This starts ordinary Play and observes three seconds or natural EOF, whichever comes first. The report separates project startup, graph setup, first consumed frame and first nonzero signal. The PCM hashes compare the submitted, unpadded samples against a fresh graph. Scores with hosted plugins use live mode for both passes because export oversampling can differ. Set `BMZ_SEEK_AT` to an absolute frame inside the score to test a seek instead. Both passes start at that frame without replaying earlier audio. `BMZ_PROFILE=seek` stresses live looping, including the return to the loop head.

If the observed window is still buffering (`seek.outcome = preparing`), the Play probe cancels, reports measured DSP time per second of music (`render_ratio`) and exits 4. No audio was played or compared. On a successful probe, `replay_ns` times a second Play through first consumption and `reused_frames` counts already prepared frames resubmitted without running the graph again.

For `BMZ_PROFILE=seek`, `replay_ns` and `head_rebuild_ns` time Play through first consumption at the same loop start, with and without the prepared pass. Both use the same paused output worker. The initial stress run withholds producer work on purpose; don’t use its startup time as the baseline for replay.

Playback and export process independent tracks, buses and plugin chains in parallel. Sidechains wait for their sources, and the mix always adds inputs in score order. Device times in `--profile` overlap; use the Play probe’s `render_ratio` to judge whether the whole graph can keep up. For a single-thread comparison, start the process doing the work with `BLOOD_THREADS=1` (for example, `BLOOD_THREADS=1 bmz render . --no-daemon --fresh -o serial.wav`).

Desk and the CLI reuse compiled patch code across launches. This does not reuse audio, notes, knob values or instrument state. A changed patch body that generates different code recompiles independently of its neighbors. Set `BMZ_JIT_CACHE=trace` for per-module hits and compiles on stderr, or `BMZ_JIT_CACHE=0` to disable disk reuse. The private object cache lives in `$XDG_CACHE_HOME/bmz/jit` (default `~/.cache/bmz/jit`); its authentication key lives separately under `$XDG_STATE_HOME/bmz` (default `~/.local/state/bmz`). Removing the cached objects forces a rebuild. Missing, unsafe or unusable storage does not prevent playback.

### Finish a record

**8 Record** offers Auto, Live and Bounce. **Auto** uses a matching verified take or starts live. Ordinary Play never creates an exact recording. **Space** cancels preparation. **J** records the loop, **W** the whole piece, **X** cancels. Browse with **Up/Down** and press **K** to play that specific take. Seeking within it, pausing, or adjusting a fader keeps that recording selected. **U** updates a stale mix, **F** re-renders, and **L** returns to Live. Recordings and their original receipts live under the user cache in `bmz/bounces`; unsaved pieces keep recordings in memory.

**Which notes will I hear?** A new recording or freeze uses the saved score (the in-memory base for an unsaved piece) with live mixer settings, **not** pending note edits. Select the edited section and open **4 Review → Lab** (**Alt+L** from Edits) to compare **A** (base) with **B** (staged), without live adjustments or freezes. **C** cancels a pending comparison. If the comparison stops before the pair is ready, press **Alt+L** to retry in Lab without restaging. Save the change before recording it. Lab is a listening test, not approval.

In **Live** playback, drag level, pan or an editable device parameter to hear it as you move. Continuous controls glide over 20 ms; stepped controls switch directly. Desk keeps the running instruments and effects when possible. Audio already rendered or queued at the device plays first. If a change needs a new graph or a new loop traversal, **Updating** appears during the handoff. Written automation and exports keep their scheduled boundaries.

```sh
bmz devices list
bmz render . --section 'refrain#2' --receipt --profile -o passage.wav
bmz stems . --only reed,air --format both -o parts
bmz check . --audio --save-baseline measurements.json
bmz check . --audio --baseline measurements.json --json
```

`render --only` changes the mix; `stems --only` captures outputs without changing what feeds a shared processor. WAV defaults to 48 kHz stereo float; `--bit-depth 16` or `24` writes integer PCM. WavPack stems preserve float samples. Exact ranges (`--frames START:END`, end exclusive) and sections use verified cached audio or replay the necessary prefix. `--fresh` bypasses cached audio, not compiled code; `--interpreted` selects the reference patch engine. `--preview` auditions either a section or a frame range from a cold start about one second earlier, rounded down to the preceding 256-frame boundary. Held notes reattack and earlier tails may be missing. Never use it for listening approval or acoustic checks.

### Move a piece between BMZ and a DAW

```sh
bmz dawproject . -o session.dawproject --stems
bmz dawproject . -o performance.mid --json
bmz import midi performance.mid --track 1 --part new_take --piece . -o new_take.mz
```

The extension selects editable DAWProject or Standard MIDI (`.mid`, `.midi`). DAWProject carries tracks, notes, form, automation, routing and device presets. Without `--stems` it does not open the plugins. With `--stems` it also renders muted stereo audio tracks, useful when the receiving DAW lacks a device or sample library. Unmute a stem **instead of** its instrument track. The archive does not install plugins or copy external sample libraries.

Run `make plugin` to build `build/BMZ.clap` on Linux x86-64. Put that file in a directory your host scans for CLAP plugins (for example `~/.clap/`), rescan, then open the DAWProject. **BMZ** is the instrument; **BMZ FX** is the stereo insert with a sidechain input. They use the host’s parameter controls and load the exported devices and patches. The old Rust plugin can remain installed: the BMZ device IDs are distinct. Re-export old arrangements to target BMZ.

`make test-clap` runs the plugin through a test host and compares exported chains against fresh stems at 44.1 and 48 kHz. This does not install it or test a particular DAW.

BMZ resolves plugin aliases and saved states as it does for local playback. In particular, a registry alias for a VST3 instrument produces a VST3 preset, even when an older export described that alias as CLAP. A missing, malformed or mismatched preset is reported, not silently attached to the wrong device.

Use `--strict` to refuse a lossy export without replacing the destination (exit 1). `--json` lists `strict_blockers` separately from `outside_format`: MIDI can't carry a mixer, for example, so that omission alone doesn't block a MIDI export.

Import writes a **new** part file or prints the source if `-o` is absent. Track numbers count from zero, including the conductor; `--channel` counts from 1 to 16. Select explicitly when ambiguous. The target piece supplies tempo, meter and sections. Import keeps performed note lengths by default and reports section cuts and unsupported controls. For named durations and an inferred gate, add `--readable 9600` to allow up to a hundredth of a beat **at each onset and release**. BMZ compiles the proposal with the target piece and checks both edges before writing.

### Work together

Open `bmz desk .` in the project, then use the same directory in another terminal. Transport and editing have separate owners. `--daemon` requires a compatible session; `--no-daemon` chooses standalone operation, not a way around a lease. A second client can leave feedback without taking either lease.

After an in-place upgrade, reopen with the new Desk. It replaces a compatible-protocol older supervisor from that installation only when idle. For versions that can’t retire automatically, close all project clients and choose **Restart this project** when prompted. Don’t connect another window during this one-time restart. Busy projects keep running; close their clients and finish jobs before retrying. An explicit daemon mode or `BMZ_DAEMON` override disables automatic replacement.

```sh
bmz daemon status . --json
bmz note . --add 'Listen to the second entrance' --part reed_line --section 'refrain#2' --op-id entrance-1
bmz changes list . --all --json
bmz request . --prompt 'Which entrance?' --candidate A:Early --candidate B:Late
bmz check . --inventory --json
```

Retry a lost reply with the **same** `--op-id` and arguments. Use `--expected-revision` to bind a write to the reviewed revision. In **4 Review**, visit Drafts, Listen, Notes, Ask or Answers. Blind picks use the public candidate number, not the hidden source ID. Play a pair before voting; a guess about X is not a vote. Foreign recordings without compatible receipts need explicit `--unverified` for blind listening. A duration match alone does not establish alignment.

In **Listen**, assign the two slots and press **L** to load. **A**, **B** and **X** switch at the current position; **Space** pauses or resumes. **R** reveals X, **F** starts a fresh trial. Voting on an unheard candidate requires a separate confirmation. The `review-abx` image scene shows a revealed example using real attachments; it does not play, vote or mark a candidate heard.

**9 Health** shows device, transport, costs and jobs. **D** runs diagnostics, **G** includes audio, **C** cancels. **Shift+T** stops playback and releases transport; **Shift+E** releases editing without deleting pending work. After a session loss use **Shift+R** to reconnect. Prefer `bmz daemon restart .` when idle. In Desk, **Shift+D** then **Shift+Y** interrupts everyone’s jobs and restarts the supervisor.

**Native BMZ uses local plugins by default.** Open a piece directly or from Library and press **Space** to play it. Browsing, opening a score and checking the resource inventory do not launch its plugins or singer. Playback, rendering and explicit device operations can run native code. Workers isolate faults, not malicious code.

Playback and export measure plugin delay after loading the preset and controls, before the first note. Desk adjusts the mix if a plugin changes delay later. For exact exports, keep latency-changing controls such as oversampling fixed during the piece. If a plugin never settles or changes delay mid-export, BMZ stops rather than publishing misaligned audio.

Use `bmz devices inspect PATH` to inspect a CLAP or VST3, `--class ID` to select a class and `bmz devices state PATH --load INPUT --out OUTPUT` to re-save state. In Desk, inspect a hosted device with **P**, **L** to load, **E** for its editor, **T** to stop, **C** to capture a session, **R** to restore, **X** to close. Captures belong to individual device slots. Two copies of the same instrument can play different captures together. To keep one across sessions, **Write** a preset and set `state` on the corresponding score device. Writing alone does not edit your score. Project playback checks and loads a sealed copy of the selected Linux module. Bundles that locate sibling libraries with `$ORIGIN` or infer resources only from the loader path may fail to load.

In **Ctrl+0 Vocals**, select a voice with **[** or **]**, **S** to synthesize, **R** to regenerate and **X** to cancel. Or use `bmz vocals . --warm --track TRACK` to prepare the voice before rendering. Configuration precedence is `BMZ_VOCAL_CONFIG`, project `vocals.json` and `voices.json`, then the `bmz` and `mz` XDG config directories. `BMZ_VOCAL_BACKEND` overrides the configured default. No weights or prompts ship with the studio. Without an external singer the built-in voice is disclosed. A configured failure stops export unless you opt into `--allow-vocal-fallback` on render, stems or audio checks. Check the receipt: `mixed` means the track includes both external singing and built-in substitutions.

Use `bmz migrate OLD --plan --json` before `bmz migrate OLD --into NEW`. Use a **new** destination. Read `NEW/.bmz/migration.json` for archived settings, pending decisions and unresolved references. Inspect `receipt audio` links: copied WAVs keep adjacent `.receipt.json` evidence. Matching bytes do not prove provenance or approval. Preserve any excluded evidence separately before retiring the original. Migration does not activate external code or convert old listening claims into new approvals.

The inventory inspects CLAP and VST3 preset envelopes, MZV3 frames, tagged JSON and native MZDS v2 metadata without opening the devices. It keeps the original bytes, including damaged or opaque states marked for review. A readable envelope is not proof of matching audio. Re-export native devices from source rather than replacing the plugin in a saved DAW session.

`make test-studio` runs isolated integration fixtures. `make test-windows` requires Xvfb and xdotool and exercises concurrent windows, recovery with pending edits and independent plugin editors on a private display. Neither substitutes for an attended hardware and listening check.

### Try an installation away from the checkout

`make dist` writes the `headless` and `full` Linux x86-64 archives to `build/dist/`. Extract one into an empty directory and keep `bin`, `lib` and `share` together. Add `bin` to `PATH`. Run `bmz docs` for the offline manual or `bmz docs skills` for the note, listening request, A/B and visualizer workflows. Copy a score from `share/bmz/examples` before editing. Full includes Desk, the playback worker and `lib/BMZ.clap`. Dependencies, licenses, checksums and setup instructions travel with the installation.

`make test-cutover` exercises both packages outside the checkout using private home directories, a virtual display and silent output. Run `python3 tools/check-cutover.py --reference /path/to/mz` after building the archives to also reopen the untouched originals in Rust. This verifies the files and audio used for handoff; it does **not** certify a DAW or sound card. Follow the [attended checks](SURFACE.md#cutover-test) before replacing an installation.

Use `python3 tools/check.py --quick --list` to preview checks for changed packages and their consumers, `--acoustic --list` for the listening-quality probes, or `--release --list` for all local gates. Omit `--list` to run the selected checks. `python3 tools/install-hooks.py` installs the optional local pre-push check. The local gates do not require personal scores or commercial plugins.

## 1. What changes for a musician

Consider a four-bar loop in the second refrain. A reed line disappears under the strings. Its fader reads a value shared with the flute.

1. **Arrange.** Loop bars 17–20. Select the reed entrance. The map still shows the whole form. A note can be addressed by occurrence, part, track and time, not just a screen coordinate.
2. **Write.** Follow the sounding note to its written event, generating call, placement, modifiers, instrument and route. The track binding explains why the two faders are linked. Jump back without losing the loop.
3. **Mix.** Drag the reed up 3 dB. Hear it immediately. Release returns the mix to its previous state while the desk offers **Reed only** or **Reed and Flute**, with old and new values. Both choices apply across the piece. The four-bar loop is a listening range, *not* consent to change a track globally. For only these bars, open the scoped automation at this occurrence instead.
4. **Review.** Stage Reed only. Compare saved versus staged at the same position, with playback gain matched. See the one-line diff, listen to the first refrain too, then apply. The flute stays linked to its original definition. If a collaborator changed that binding meanwhile, keep the proposal and show why it needs another review.

[Four views of this session](desk.html) share a camera and an output label. In Mix, [inspect the Air bus patch](desk.html#patch) to see why changing the tone there would affect **both** players even after detaching the reed fader. The study lets you switch views and select patch nodes. The audio and session data are illustrative; the proposed app is native.

### Starting with nothing

**New piece** opens a blank four-bar form, one named part and a playable built-in instrument, not a template browser or a plugin scan. Choose a length, meter and tempo, then play with Keys even while transport is stopped. The last phrase is visible. Drag over the attacks worth keeping, replay just those, and send them to Sketch. Hear the loose version before choosing a grid. Show where the phrase will land and flag notes that would be clipped. Undo returns both the sketch and its capture, not just the drawing.

The first save writes an ordinary standalone `.mz` file. On an empty part write readable notation directly, not an override of silence. A second part can stay in the file; **Split into parts** previews a `spine.mz` directory and checks that the performed result survives the move. Never force a conversion to use Desk. For repeated material, identify the shared rule before editing: change its definition for all occurrences, or make one exception here.

Desk's source view is a browser, diff and precise editing surface, not another general-purpose IDE. **Open in editor** hands off the file and range. On return, show what recompiled, reattach safe selections and hold every draft whose meaning changed. If no editor is configured, copy the location. A user who only writes text gets the same preview, checks and review history without opening a window.

### Making the reed adjustment from a shell

In the trial directory above, start with the unmodified piece. **Make a staged change an explicit input to ordinary commands.** CLI and Desk share the same saved source and review records; reopen an unambiguous draft in Desk with **O**, or use `bmz desk . --change "$change"`.

```sh
bmz stage . --node reed --param gain_db --from=-12 --to=-9 --local \
  --summary 'Bring out the reply' --json
# Use the returned change ID as $change.
bmz render . --section 'refrain#2' --receipt -o saved.wav
bmz render . --section 'refrain#2' --change "$change" --receipt -o trial.wav
bmz check . --audio --change "$change" --json
bmz request . --blind --prompt 'Which balance makes the reply easier to follow?' \
  --candidate A:First:saved.wav --candidate B:Second:trial.wav
# Listen first. Match the chosen file number to the ID in .bmz/listen-<request>.json.
# Only if B won and the composer approves the level change in both refrains:
bmz apply "$change" --path . --as-reviewed trial.wav.receipt.json --acknowledge-whole-piece
```

`eval`, `check`, `render` and `stems` take a `--change` ID or comma-separated ordered batch. No flag means saved source, **not** every pending experiment. `--as-reviewed` checks the candidate’s changes, source, patch, tuning policy and audio before publication. A passage receipt vouches for that passage only. It cannot certify the rest of the piece, an opaque plugin’s private inputs or a human preference. A vote is not an apply operation.

Keep the familiar command families, machine reports and failure classes. Make `stage --json` return the scoped impact and a review token when a choice is required, rather than making an agent scrape prose. Add a **Copy command** action for any reproducible Desk job. When its inputs are still private drafts, offer to stage them first. Never silently substitute the saved piece.

Treat the CLI, durable records and private worker protocol as three different compatibility promises. Keep the public report shapes and field meanings consumed by existing scripts, add optional fields rather than silently renaming them, and publish fixtures for each supported schema. Version the human-readable store with explicit importers. Require matching builds for private worker messages, shared-memory layouts and checkpoints; never turn those layouts into long-term project formats.

### What stays text, and why

Keep `.mz` as a purpose-built, data-oriented music language. A player should be able to read a bar, edit a chord, see units, check one part while another is broken and review a diff without installing a general-purpose programming toolchain. Requiring Blood code for scores would lose safe evaluation, source-preserving edits and useful music diagnostics. MIDI would lose even more. Do not introduce a second project file that can disagree with the score.

Use one lossless `.mz` front end for old and new work. Target unchanged opening of current sources, including all shipped modules and examples. Improve diagnostics and editing first. Propose syntax changes only against demonstrated composition friction, with a checked rewrite of affected sources and a musical equivalence test. Keep recipes in editable `.mz` modules, primitives in Blood. No permanent parallel dialects.

## 2. Desk: one map, four work surfaces

The permanent strip answers **where am I, what is playing, and what would I change?** It shows the project and revision, transport, loop, bar/beat and elapsed time, meter/tempo, output identity and stereo master. The song map remains above every surface. Click to seek, drag to mark bars, double-click to loop. The selection includes the track, occurrence, optional event or control, and half-open span. All four views use it. A loop, a selection and an edit scope are distinct.

| View | Primary task | Tools that come with it |
| --- | --- | --- |
| **Arrange** | Hear the piece and locate a moment. | Bus-grouped lanes, notes, words and phrase zoom, harmony, dynamics, automation, CC and expression; follow, zoom, resize, collapse, solo and mute with the reason a route is quiet. A distraction-free listen command hides secondary controls. |
| **Write** | Understand or change the music. | A linked source browser, chromatic Sketch and performed-event overlay. Show written ticks against actual attacks, delays, steals and ties. Scale/chord guides tint rather than hide pitches. Draw, move, resize and undo locally. Pin a draft when navigating away. Open Keys underneath any view. |
| **Mix** | Trace or rebalance the signal. | Grouped strips and pinned master; jump to a route, graph or ranked processor list without changing selection. Drill into an instrument or insert with **Inspect patch**. Explain linked values, automation, captured inputs and plugin state before writing. |
| **Review** | Decide what to keep. | Changes, listening requests, answers, notes and exact A/B/X. Read a proposed diff beside its audible scope. Review a batch, identify conflicts, apply or discard. Checks and exports open at the affected object rather than in a detached log. |

**Supporting surfaces.** A searchable Library holds pieces, partials, archived revisions and recording history. A picker switches targets; compatible bar maps keep playback, camera and loop, incompatible switches pause and reset explicitly. An inspector follows the selection but can be pinned. A compact job shelf owns progress, cancellation, failures, diagnostics, gates and render receipts. Expand it for cache decisions, audio health, actor/lease status and recovery. A delivery sheet previews format losses before writing MIDI, DAWProject, WAV or stems. The CLI remains fully usable without Desk.

**A visual system for long sessions.** Matte graphite surfaces, high-contrast text, tabular figures, small stable channel numbers and aligned beat columns. Use a warm vertical line exclusively for time, a light yellow-green selection with an outline, muted hues for families, and labelled amber for unresolved work. Reserve red for clipping and actual failure. Prefer a precise horizontal value or fader to a wall of knobs. Show the full identifier on focus. No gradients posing as hardware, drifting playhead labels, moving panels during a drag, or critical hover-only controls. Motion is functional; honor reduced motion.

**Density and input.** Design at 1440×900; qualify from 800×560 through wide and scaled displays. At narrow widths pin the transport and map, show one main surface and replace the inspector with a reversible sheet. Collapse context to labelled summaries before shrinking type. Virtualize long lists and clip by both time and visible lane. Keyboard and left-button paths must reach every action. Text input, modal decisions, comparison shortcuts, armed performance keys and global commands have explicit precedence. Show when keys are armed even if hidden. Escape dismisses one thing; loss of input releases owned notes. Shortcut help comes from the command registry. Give the roll a navigable event list, graph a route list and meters numeric readings.

**States are part of the design.** Empty Library offers Open, New piece and examples. A broken edit shows diagnostics alongside the last playable revision, never a false live cursor. A stale bounce stays identifiable and offers Update or Back to live. Missing samples, a vocal preview and a failed plugin each have different states. A worker crash stops playback, retains edits, and offers Restart last confirmed or Load current score. Never resume held notes, an X trial or an editor automatically. No output device still permits all offline work.

### Patch inspector · inside the device

**Flow shows what a device connects to. Patch shows how it makes the sound.** Open **Inspect patch** from a strip's device, a Flow node or a `.mz` patch call in Write. It takes over the center of Mix, not a fifth workspace or a floating window. Keep the passage, transport and output label. The breadcrumb names the track or bus, slot and instance; Back restores the previous selection, focus, zoom and scroll.

In the [Air example](desk.html#patch), `tape_warmth` has two independent low-pass filters but only one tone control. Select `lpf_l` to see the left input, cutoff and soft clip it feeds. Select **Tone** to light both branches. The definition says **11.5 kHz**; this call says **8 kHz**. The inspector shows who supplied each value. A musician can answer “why is the flute darker too?” without reading compiler instructions.

- **Read the signal path.** Start with named nodes, inputs and outputs, left to right. Label channels and ports. Distinguish audio, modulation and delayed feedback by line style and text. Show a delay read/write pair as one memory boundary, not an instantaneous cycle. Fold helpers and repeated banks; expand a particular element to see its own state. Offer fit, zoom, search, upstream/downstream isolation and a keyboard-navigable list with the same selection.
- **Follow the source both ways.** Selecting a node highlights its inputs, consumers and exact expression, including operators nested in `out`. Jump to the definition, caller or automation lane, then back. From a shared definition, choose an instance or inspect defaults only. Show units, default, bound value, automation at the cursor when known, per-voice versus shared state, oversampling and why a control is fixed at compile time. Never present a scheduled value as a measured signal.
- **Inspect without changing sound.** The diagram is read-only. A parameter change goes through the normal Mix audition and review path; structural edits belong in `.mz`. No second patch file, live rewiring or implicit solo. Show which revision the graph describes. If the current source fails, keep the last valid graph clearly marked with a link to the error. Frozen audio, bounces and external recordings are not live node readings. For opaque plugins and native devices without a patch body, show only documented ports, parameters, provenance and routing.

## 3. The shared model

**Do not build a CLI renderer and a second, approximate Desk renderer.** Build one compiler and one block processor. Live and offline execution have different drivers and deadlines, not different musical semantics. The following are values with explicit owners, not services mutating a global session.

| Value | Meaning and lifetime |
| --- | --- |
| **Source snapshot** | Ordered file contents, membership, import roles, assumed routes and editable boundaries. Identifies the bytes the user reviewed. Used for conflict detection, not as the sole audio cache key. |
| **Score** | Typed quantities, conductor and local clocks, form, placements, written tones, ties, voicings, syllable spans and origin links. Immutable per compile. |
| **Performance** | Generic and instrument-specific tones, continuous gestures, voice assignments and control lanes. A track selects a performance; the same part need not sound the same through two players. |
| **Plan** | Validated graph order, latency, buffer lifetimes, rate, event streams, device descriptors, assets, capture points and state requirements. Bound once before processing. Mutable DSP state belongs to one executing instance. |
| **Change** | Target, base, operation, approved impact and preconditions. Resolves once into proposed source and a checked result. Audition, render, review and apply consume the same semantics. |
| **Recording** | A particular stream or file with scope, realization, exactness and evidence. A cache hit reuses the original recording's evidence. A playback acknowledgment identifies what actually reached the sink. |

### Time, identity and edits

- Represent beats and durations exactly through placement. Preserve the 960,000-tick quarter-note grid at the score boundary. Divide fitted runs by rounding each boundary from the run origin; seven fitted attacks in one beat end at 960,000, unlike seven copies of a rounded seventh. Never advance musical time by repeatedly adding rounded seconds.
- One clock maps half-open score intervals through pickups, meter changes, local bars and tempo integrals to seconds and frames. Round a shared frame boundary once, ceil the form end, and account separately for latency and final tail. Use the same map in the ruler, compiler, sampler, gates, plugin transport, MIDI and exports.
- Keep structural musical identities separate from byte spans, dense runtime indices and build fingerprints. Preserve the origin of generated tones through calls, transforms, overrides and performance. A comment shifts a diagnostic, not a humanization seed. For host-replayable instrument variation use inputs available to the host, such as pitch and onset, not an internal tone number.
- Incremental analysis keys include what a declaration actually reads. Rediscover membership on disk loads. Reuse immutable products and rebase spans; check warm results against cold compilation. Never reuse a patch table merely because two instances share a name.
- Start source changes as **value edits**, **passage rewrites**, or **pinned overrides**. Preserve comments, unit spelling and unedited bytes. Follow literal bindings; refuse unsafe inversion of calculations. Explicitly detach or review all linked controls, and acknowledge shared buses. For passages, display incoming sustains and choose protect, ring or clip as appropriate. A pinned edit binds to the original event's meaning. No lossy conversion of a recorded take into notation.

### Execution and trust boundaries

A Blood workspace groups small packages by dependency direction. The following are responsibility boundaries, not a demand for a new package per noun.

| Boundary | Owns | Must not own |
| --- | --- | --- |
| `score` | Lossless syntax, evaluation, library resolution against supplied inputs, time, music types, origin index and edit planning | Disk publication, OS windows or device handles |
| `sound` | Device schema, performance lowering, patch verification, routing and render planning | A private language parser or UI state |
| `dsp` | Preallocated processors, state layout, scalar reference and optimized kernels, block execution | Files, blocking, plugin discovery, user strings or an allocator in the process path |
| `studio` | Snapshots, edits, transactions, jobs, artifacts, checks and interchange; typed service interfaces | User-interface layout or duplication of sound rules |
| `platform` | Filesystem durability, private IPC, audio/MIDI, codec, JIT and plugin ABI adapters | Authoring policy, arrangement or mix semantics |
| Applications | `bmz` CLI and daemon/worker roles, `bmz-desk`, live worker, `BMZ.clap` entry points | A second source of defaults, checks or device math |

Put shared data in the lowest package that needs to define it; split schema from implementation to keep dependencies acyclic. Describe a device once: stable parameter IDs, dimensions, display/storage conversions, ranges, clock policy, modulation, ports, latency, snapshots and export support. Derive validation, dense bindings, Desk controls, `devices`, help and host parameter maps from it. Descriptors are not implementations: each needs a sound test and a state test.

During patch lowering, retain a separate **inspection map** from authored nodes and expressions to operator IDs, typed edges, parameter dependencies, state ownership and output ports. Include caller, helper expansion and `map` element paths so one source line can have many distinct instances. Build this from the same verified program used by the interpreter and compiler, before backend optimization. Key it by source revision and instance, not by transient instruction offset. Lay out only expanded groups off the audio thread. The viewer needs no audio taps, JIT disassembly or second evaluator.

`bmz` operates headlessly without a display, audio device or daemon. `bmz desk` launches its native sibling. Both submit typed commands with immutable inputs. A project supervisor shares compilation and leases and starts disposable offline jobs. Standalone mode uses the same dispatcher and transaction code. Third-party plugins never load into the CLI controller, Desk or daemon. Saved and unsaved jobs both get supervised processes. Keep full audio local to the worker; send verified file references, progress and measurement reports, not PCM through a UI control socket.

One long-lived **live worker** owns the audio device, MIDI timing, live plugins and editor windows. One crashing plugin can interrupt this worker, not destroy the desk. Build replacements off the processing path; publish at block boundaries and retire old state off-thread. Stamp commands and results with a session, generation, revision and job identity. Discard stale completions. Distinguish requested, installed and consumed output, including transitions. On ambiguous cancellation stop the worker rather than play a different score under the old label.

### Deadline rules

The device callback drains a preallocated stereo single-producer/single-consumer ring, zero-fills shortages and records missing frames. It neither computes the graph nor waits for it. A deadline-bound producer reads fixed-capacity event queues, processes dense blocks with defined equal-frame ordering and a stable reduction order, and publishes meters through replaceable slots. Coalesce live continuous controls, preserve note releases and stop, and surface event loss. Never cache or freeze a compromised render. No file I/O, allocation, freeing, formatting, lock acquisition, dynamic dispatch by name, task scheduling, JIT compilation or synchronous worker RPC on these hot paths.

The exported CLAP is harder: the host invokes processing directly. There is no device ring to hide a blocking runtime entry. Test *first* and steady calls on foreign host threads, in-place buffers, instance interleaving, preset changes and teardown. Keep ABI, thread setup and error translation separate from the Blood DSP. Copy only when the host aliases buffers in ways the Blood borrow contract cannot represent. A trap is a failed block, not a valid zero result. Never let errors unwind across an ABI.

### Determinism and cost

1. Compile `.mz` patches to one bounded, typed operator program with lexical state slots. Execute a reference interpreter and a compiled path from this program, not two sets of operator semantics. Generate native code off-thread; pin floating-point policy, denormals, operation order, table layouts and helper functions. Require identical sample bits and interchangeable state in the qualified build. Reject unsupported lowering explicitly.
2. Plan backwards from requested outputs. Selected-track mix and isolated stem capture are different operations. A sidechain can be needed without being audible. Preserve its timing. Compensate node latency and drain tails. Stream analysis and file output; a master-only check must not retain every stem. A four-minute 48-track stereo float capture at 48 kHz would otherwise hold about 4.42 GB just for track samples.
3. For exact ranges, use bounded history where proven, verified state checkpoints elsewhere, or replay the prefix. For opaque processors use a verified full recording or run from the start. A nondeterministic plugin can produce a different fresh performance: distinguish *same recorded samples* from *same execution policy*. Live seeks restore notes and controls at the cue, not audio history. Neither live audition nor explicit export preview is a verification input. Live controls use the established 20 ms glide where applicable; scheduled automation lands on its frame.
4. Key reuse by effective upstream routes, event prefix including lookahead and ongoing gestures, parameters, resources, plugin binary/state, singer inputs, rate, block configuration and audio build. Preserve eligible prefixes after later edits. Reject corrupt entries; bound each cache and in-flight writes. A cache write failure is not a failed recording. A missing resource is not a cache miss to be replaced with silence.
5. A receipt distinguishes exactness, source identity, realized performance, PCM before encoding and file bytes. Include input coverage, degraded modes and cache decisions. Do not confuse a verified file with an approved decision. Freeze is a graph cut, bounce is an immutable listening artifact, and a saved deliverable is not an evictable cache entry.

## 4. Blood: what to reuse, what to prove

The local `blood` launcher resolves to anomalyco **0.0.19**. I would start the implementation with a project pin of **0.0.23**, not change the global installation. It is a [published release](https://github.com/anomalyco/blood/releases/tag/v0.0.23), not a stability guarantee: upstream calls Blood [early pre-alpha](https://github.com/anomalyco/blood/blob/v0.0.23/README.md). Check in `workspace.blood`, the dependency lock and a reproducible native dependency manifest together. Update only after replaying the qualification suite. This proposal did not install or benchmark either release.

| Decision | Evidence and qualification |
| --- | --- |
| **Use native `ui` / `ui.app`.** | The [release toolkit](https://github.com/anomalyco/blood/blob/v0.0.23/pkg/ui/README.md) supplies layout, text, lists, editor and headless input tests. Linux GPU work needs Clang 19+, Vulkan, wgpu-native v29 and the documented windowing/font dependencies. Canvas limits are 256 strokes and 128 triangles. Batch visible geometry via meshes/tiles; test that the last event is drawn and hittable. Linux lacks native horizontal scrolling, Wayland IME and screen-reader support in this release, and the desktop API only delivers left clicks. Use an explicit navigator, keyboard panning, project picker and event list. Qualify missing accessibility/input paths or provide a narrow host bridge; do not claim platform support from a screenshot. |
| **Reuse `audio` selectively.** | [WAV, FFT, resampling, DSP and measurement code](https://github.com/anomalyco/blood/blob/v0.0.23/pkg/audio/README.md) are candidates, not a drop-in engine. Test against known signals and the reference contracts. Do not adopt its separate score DSL. Its [mono ring](https://github.com/anomalyco/blood/blob/v0.0.23/pkg/audio/core/ring.blood) is not evidence of a cross-thread stereo output queue. Qualify first-party FLAC, TOML, XML, ZIP and watch packages independently. Bind libwavpack where needed. |
| **Make effects explicit.** | Use `needs`, `fails` and `provide` for data access, clocks, process launch and sinks. Constrain every workspace package, not just applications. [Capability restrictions](https://github.com/anomalyco/blood/blob/v0.0.23/docs/guide/packages.md) are not a sandbox or proof of purity. Use [property tests and bounded models](https://github.com/anomalyco/blood/blob/v0.0.23/docs/guide/testing.md) for time, leases and publication; distinguish sampling from proof. Put zero-allocation/copy [budgets](https://github.com/anomalyco/blood/blob/v0.0.23/docs/guide/perf.md) on test wrappers. Instrument native allocations, frees, locks and deadlines separately. |
| **Keep foreign code narrow.** | Use [C ABI exports, services and generated headers](https://github.com/anomalyco/blood/blob/v0.0.23/docs/guide/ffi.md) for PipeWire/ALSA, plugin boundaries and required codecs. Prefer a Blood static library plus a thin C shell for the CLAP [`clap_entry` data symbol](https://github.com/free-audio/clap/blob/main/include/clap/entry.h); a function export alone is insufficient. Use C++ only to translate VST3 SDK object/lifetime calls if needed. Test symbol visibility, nullable pointers, aliasing, ownership and runtime thread entry. No legacy Rust services. Keep model-specific Python only behind the optional singing-worker protocol where the model runtime requires it. |
| **Prove patch compilation separately.** | First candidate: a Blood emitter targeting a pinned [LLVM ORC LLJIT C API](https://github.com/llvm/llvm-project/blob/main/llvm/include/llvm-c/LLJIT.h), which LLVM itself marks experimental. Verify code size, compile latency and exact state exchanges with the interpreter. If it cannot pass, change the backend, not the sound contract. Do not assume the Blood compiler provides an embeddable JIT. |

## 5. Collaboration, migration and cutover

**A commit protocol, not two writers.** Keep immutable human-readable note, request, answer, change and operation records. Separate append-only feedback from edit and transport leases. Use connection-bound client IDs, lease epochs, expected revisions and operation IDs with durable receipts. Run stage, replace, discard, rebase and apply under one mutation authority, including the standalone lock path. This deliberately tightens a current distinction: `muz2/crates/muz-cli/src/cli_collab.rs:374–415` stages directly in the store. A forced standalone invocation must never bypass a live lease.

For publication: lock the project, recover any prior journal, check loaded membership and contents, resolve the reviewed scope, compile proposed buffers and compare the resulting effect. Verify the base again before publishing. Write and sync a redo journal, publish source and records with same-filesystem atomic replacements, sync directories, then publish the revision last. Readers requiring a consistent multi-file snapshot use the store, not raw filesystem notifications. Preserve metadata and refuse unsafe targets. A crash must recover to a coherent revision; a lost reply must not apply twice. A batch can be reviewed as one ordered set; individual conflicts stay visible and never authorize a broader edit.

An editor outside BMZ need not honor the lock. Store before/after identities and recoverable originals in the transaction. On recovery, finish only entries still at the recorded base, skip entries already at the new version, and stop on a third version. Preserve any displaced external edit and offer a three-way diff rather than overwriting it on retry. Atomic replacement of one file does not make multiple files atomic to an outside reader.

**Migration is an explicit operation on a copy.**

| Input | Policy |
| --- | --- |
| `.mz`, local modules, standard library, packs and assets | Read and check in place without mutation. Proposed `bmz migrate ROOT --plan` lists membership, unresolved dependencies and proposed writes. `--into NEW` requires a fresh destination. Preserve source bytes, comments and relative layout. Map external assets explicitly; no copying private vaults or downloads. Verify the new tree independently. |
| `.muzdesk/`, review audio and pending work | Import into a new `.bmz/` store in the copy. Preserve IDs, links, votes, comments, history, supersession and operation evidence. Revalidate attached file hashes and reviewed impact. Never replay an old in-flight transaction with a new engine; require a consistent source snapshot first. Unprovable edits remain inspectable, not auto-applicable. Keep the original untouched. |
| Configuration and caches | Resolve existing plugin and singer settings through an explicit import report, with provenance and relative-path handling. Never run a project-supplied command merely to open or inspect a project. Use private, project-keyed `bmz` runtime and cache roots. Rebuild checkpoints, previews and freezes. Inventory irreplaceable takes and decision audio before treating a cache as disposable. |
| DAW sessions and presets | Ship distinct BMZ instrument and FX plugin IDs so old sessions still open with `Muz2.clap`. Read supported legacy native state and plugin envelopes in the migration tool, re-export from source and grade losses. Keep original bundles and presets; do not rewrite a third-party DAW's private session. For untranslatable state retain reference audio and block an exact migration claim. |

A migration report reconciles every input as preserved, converted, regenerated, missing or requiring review. Compare event and timing data, render matched passages, inspect calibrated differences and listen blind before adopting a converted project. Switch launchers and agent recipes only after acceptance. Rollback is opening the untouched original with `mz`; export a diff of subsequent BMZ source work rather than dual-writing incompatible stores. No time-based removal of the old installation.

## 6. Build order and release gates

**Each gate ends in a user journey.** Numbers indicate acceptance order, not a calendar estimate. The [matrix](SURFACE.md) defines the surface each gate must close. Start expensive investigations at G0; once the shared contracts work, language, audio, studio and host integration can proceed in parallel. One owner per shared schema and one integrated demonstration per gate.

**Desk design review stays part of each change.** For an affected screen, compare native before/after frames at 800×560 and a normal desktop size on the same piece. Complete the musician’s task with pointer and keyboard. Have one independent reviewer check what is audible, what is selected, where the next action takes you and what disappears at the smaller size. Fix misleading state, lost information and blocked interactions before the milestone; keep cosmetic refinements separate.

**Design before changing Arrange.** After `make studio`, run `uv run design/desk/review.py` with Chrome or Chromium installed. The first run fetches Playwright and checksum-pinned public [Bleed](https://bleed.build/) editor assets. The editor runs locally in an isolated offline browser; no hosted agent session, project upload or Desk runtime dependency. Open the printed `index.html` and use Tab and the arrow keys to switch between native Desk and two editable studies of `examples/centrifuge_band.mz`. A fresh `build/desk-review-*/` also contains `Arrange.bleed`, the controls board, DTCG tokens and a Blood control sample. Edit a copy in Bleed and pass its path to the same command to review it without overwriting it. Keep the five top-level frames and their dimensions. The study sources in `design/desk/` are versioned; apply accepted edits there, not to generated PNGs.

**G8b · One Arrange, two views.** Start in **Structure**. Show where each written part plays, link repeats by definition, and bound local overrides to the bars they replace. These are source regions, not draggable clips. Keep expressive notes visible inside them. **Performance** removes the regions to open up the lanes. Switching must leave the camera, selection and transport alone. Both views share one bus tree, pitch or drum gutter, ruler and hit geometry. At both sizes distinguish the stopped playhead in Intro from the selected kick in bar 5, and the three bus members from vocal. Check that the guitar’s second chorus links back to the first except for its last two bars, and trace both the override and original declaration. Compare both native frames against the studies and repeat with real input during playback.

| Gate | Deliverable and exit condition |
| --- | --- |
| **G0 · Feasibility** | Lock a reproducible headless and GPU build. Draw and hit-test a dense, zoomable, 48-track reference scene. Drive prepared Blood DSP through a paced sink and a real CLAP test host on foreign threads. Prove nullability, first-call allocation behavior, plugin entry, state save/reload and teardown. Compare an interpreted and compiled stateful patch. Run a journal interruption/retry experiment. Record pass, blocker or replacement approach for each before expanding. |
| **G1 · One decision** | Open a small two-track `.mz` piece with a repeated section, a shared level and a stateful bus. Play in Desk, trace one sound, stage one local edit, render A/B through the CLI without copying the project, compare in Desk, apply, reopen, and reproduce B. Repeat with the binding externally changed and a crashed worker. No source loss, false approval or Rust call-through. |
| **G2 · Write a piece** | Complete the language, provenance, incremental compiler, generic and specialized performance plans, Sketch, Keys, Library, source navigation and static checks. Check every shipped input and isolated part. Exercise invalid edits, draft retention and source projections. |
| **G3 · Finish a record** | Complete all native sounds, physical models, SFZ and zone samplers, both patch paths, mix routing, exact renders, acoustic gates, profiling, receipts and delivery of audio. Qualify Mix/Flow, the patch inspector for instruments and effects, freeze, bounce and live versus exact behavior on native projects. |
| **G4 · Work together** | Complete concurrent CLI/Desk, live input/output, external hosts and editors, vocal workers, review, recovery, durable migration and real integration fixtures. Verify incompatible clients, corrupted artifacts, worker death and operator-controlled recovery. |
| **G5 · Hand off and cut over** | Ship native CLAP instrument/FX, DAWProject and MIDI flows, distribution, offline help, examples, state tools, skills and gates. Qualify an attended host and audio-device session, rehearse migration and rollback, and resolve every remaining matrix row. Only now recommend replacing `mz`. |

**What a pass means.** Compare canonical score and control semantics across implementations; do not require identical private IDs, warning prose or floating-point output for a deliberately retuned instrument. Within one qualified BMZ build, exact sections of a deterministic execution must equal the matching full-render PCM bits, cold and warm. Alternate patch paths must agree on samples and state. Across engines require unchanged musical intent, format and timing obligations, agreed per-device tolerances and explicit human acceptance of changed timbre. A loudness number alone cannot approve the replacement.

**Budgets to qualify, not measurements.** At 48 kHz a 256-frame producer has 5.33 ms; a 480-frame sink period is 10 ms. On a declared reference machine target zero missing frames in the paced qualification session, zero hot-path allocations/frees/locks, and producer p99 below 75% of its period on the agreed interactive fixture. Report worst blocks, misses, callback wake delays and sample counts separately. Target p95 under 16.7 ms for warm pan/zoom at 60 Hz and under 100 ms for a warm single-part edit on the 24-track fixture. Compare 8/24/48-track and generated-pattern workloads with the same settings; measure peak memory separately from retained capture bytes. Do not extrapolate from a silent test to hardware latency.

**Stop conditions.** If the host callback cannot be made safe, keep the plugin gate closed and isolate the runtime-entry problem; do not hide a second DSP engine in a shim. If the toolkit cannot draw and hit-test the stress scene, test a dedicated batched surface inside Blood before building the remaining panels. If a musical difference cannot be explained, keep the reference and the disputed case open. A partial launch is useful for trials, not a declaration of parity.

**First implementation decision:** authorize G0 and the G1 acceptance fixture together. The most valuable proof is not that Blood can play a tone. It is that a musician can change one thing, know exactly what changed and hear the same result after reopening the source.
