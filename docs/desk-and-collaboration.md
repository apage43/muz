# `mz desk` & Multi-Client Collaboration Reference

`mz desk` is a native GPU studio companion (`rune` + `wgpu`) that edits `.mz` pieces non-destructively through bidirectional lenses, attaches to a per-project lease-fenced `mz-daemon` shared with `mz` CLI invocations, and persists studio collaboration records in `.muzdesk/`.

---

## From a four-bar phrase to an approved mix

In [Four bars, two ways](language-reference.md#four-bars-two-ways) the low C lands with the lead’s C just before the final G on the second pass. Does it sound like a second player or merely a thicker melody? Try raising the low part by 4 dB. Keep the written notes and the lead level fixed.

Start in an empty directory. Take the example from `mz docs lang` and split it into three files in a new folder called `take`. Keep each declaration in just one file.

| File | Lines from the example, in order |
| --- | --- |
| `take/spine.mz` | `piece`, `meter`, `tempo`, `key`, `form` |
| `take/lead.mz` | Everything from `let written` through `part melody`, the complete `override` block, `track lead` and `check lead` |
| `take/low.mz` | The `use` line, `let reply`, the whole `part answers` declaration and `track low` |

The lead releases each note at 85% of its written length. The override replaces bar four of `call#2` alone. Play that ending against the first one. You should hear the same rising line twice and a fresh G after the second C. The low player can check and render independently because both parts pick up the same spine.

```sh
mz check take/lead.mz
mz check take/low.mz
mz render take/low.mz --section 'call#2' -o low.wav
mz render take --section 'call#1' -o first.wav
mz render take --section 'call#2' -o take/A.wav
```

For a diagnostic exercise, change the last `g4:q` in the override to `a4:q`. Run `mz check take/lead.mz`. The range check flags A4 above the G4 ceiling. Restore the G before continuing.

Stage the fader move. In this fresh example there is exactly one pending edit. The copy includes its record, so applying the same ID there gives you a B render while the original stays at −12 dB. In an ongoing session, Desk’s **Review → Edits** can audition pending changes directly.

```sh
mz stage take --node low --param gain_db --from=-12 --to=-8 --summary "Bring out the reply"
mz changes list take
edit=$(basename take/.muzdesk/changes/*.toml .toml)
cp -R take try-b
mz apply "$edit" --path try-b
mz render try-b --section 'call#2' -o take/B.wav
mz request take --prompt "Which balance leaves room for the last G?" --candidate 'A:As written:A.wav' --candidate 'B:Stronger reply:B.wav'
```

Compare A and B in Desk’s **Review → To answer** or in your player. Desk matches the playback levels. Listen for the start of the low C under the lead. Record one choice. The commands below assume you chose B and are answering from the shell. If you voted in Desk, skip the answer command. If A won, use `--pick A` and replace the apply command with `mz changes discard "$edit" --path take`.

```sh
request=$(basename take/.muzdesk/requests/*.toml .toml)
mz request take --answer "$request" --pick B
mz apply "$edit" --path take
mz check take --audio
mz render take --section 'call#2' -o final-call.wav
cmp take/B.wav final-call.wav
mz render take -o answer.wav
mz dawproject take -o answer.mid --json
```

For A, compare `take/A.wav` instead. A silent `cmp` means the selected section and the applied score rendered byte for byte alike. The audio report separates measured loudness and peaks from pass/fail rules. Keep the WAV for sound and the MIDI for editable notes. Read the export report for timing approximations.

## 1. `mz desk` Workspace Layout

1. **Top Transport & Workspace Bar:**
   - Library sidebar toggle (`Ctrl+B`), piece switcher (`Ctrl+K`), previous-target A/B toggle (`Ctrl+\``), transport controls (`Play`/`Pause`, `Loop`, `Follow`), `bar:beat` + `Seconds` readout, active section/chord/meter/tempo context readout, live stereo master meter, playhead lyric readout when vocal parts carry lyrics, a reminder when QWERTY note entry stays armed with Keys closed, the A/B/X render-comparison pill when comparing rendered clips, and workspace tabs (`Mix`, `Flow`, `Sketch`, `Keys`, `Source`, `Review` — toggled with `Ctrl+1`..`6` or `2`..`6`/`K`).
   - During vocal synthesis, the top bar counts phrases across the piece, including cache hits. On narrow screens it shows a percentage. Hover for the full count. The status bar shows the active track, its phrase count and elapsed time for the job. SoulX reports progress after writing each phrase. Other workers may report only when a batch finishes. **Cancel** stops further tracks. The current batch can still finish and populate the cache.
2. **Center Stage & Bottom Dock:**
   - **Arrangement (`Timeline`) or `Source` Stage:** `FormSpine` section markers (click to seek, drag `> 4 px` to select bars, double-click to loop), chord ruler (`ChordSpec`), and per-track lanes with live peak meters, indirect bus-mute / solo dimming, and automation sub-lanes, or a full-stage `.mz` source browser (`This piece`, `Project modules`, `Standard library`) with pending-edit diff previews and a 4 Hz `Now playing` gutter marker (`Live notes` when exact tone provenance is active, `Live declaration` on fallback) that tracks audible sounding lines and clears when playback stops.
   - With automation folded, Desk shares spare height across vocal lanes and the selected track. Dragging a lane edge fixes its height. Zoom out to see phrase starts or in to read individual syllables. Hover over a shortened phrase to see the full line.
   - Open Sketch and Keys together to reduce Arrangement to the song map. **Mute score** beside the Sketch track silences its written notes while you play the instrument. Check **Keys armed** beside the keyboard before typing. Press `Esc` to disarm it.
   - **Bottom Dock (one at a time, resizable):**
     - **`Mix`:** Channel strips built from `DeviceSpec` (`ParamScale`, `automatable`, `per_voice`) with relative-drag faders, pans, M/S toggles, a pinned Master strip, and the **`Auto | Live | Bounce`** playback-source selector. Strip faders and pans stage `gain_db`/`pan` on the track or bus; device knobs stage `DeviceSpec` parameter IDs on `<track>.instrument`, `<track>.<insert>`, or `<bus>.<insert>`.
     - **`Flow`:** Hierarchical signal-flow `List` and `Graph` views (`Piece → Bus → Track Chain`), per-node CPU % (sampled 1 block in 8 during live playback), and persistent background **`Freeze` / `Unfreeze` / `Refreeze`** on tracks and eligible buses (cached under `.muz-freeze/`). Bus Freeze checks upstream routing safety (refusing buses whose inputs have external pre-fader send or sidechain taps with plain-English tooltips, while keeping the frozen bus's own fader, pan, and M/S live).
     - **Flow → Devices** ranks individual processors by CPU use. The reading says whether it came from live playback or an offline measurement. **Needs replay** marks a device that declares it cannot save exact state. Select a row to inspect the chain, or **Source** to visit the constructor and its caller. Generated stages lead back to their track or bus.
     - **`Sketch` (`muz-sketch`):** Switchable chromatic roll with `Off`/`Scale`/`Chord` harmonic tinting resolved from `FormSpine::key` and `FormSpine::chord_at`, exact `ScoreTick` grid snapping (`Alt` for unsnapped drags), incoming-sustain boundary indicators, and target-local draft isolation (unsaved Sketch edits stay preserved per piece target across switches and failed staging, with an inline notice to jump back to a kept draft).
3. **Right Rail (`Review` or `Inspector`):**
   - **`Review`:** Lists all listening requests (`To answer`), `Notes`, and pending `Edits` from `.muzdesk/` with plain-language edit classifications (`Value edit`, `Passage rewrite`, `Pinned` — corresponding internally to `Iso`, `Proj`, `Opaque`), live `.mz` diff previews, per-card or batch **Apply all** (rebasing remaining edits between applies and reporting any edit that cannot apply), **Discard**, and loudness-matched A/B/X comparison (choose any pair of attached bounces).
   - **`Inspector`:** Device parameter controls and state for the selected track or bus device, track/bus Freeze controls (displaying `Captured inputs` on a frozen bus, and a `Captured by frozen bus <bus>` banner with one-click `Unfreeze bus & edit` on any locked upstream strip), plus clickable vocal phrases that highlight live during playback.
4. **Optional Bottom Virtual Keyboard Strip (`muz-kb`) & Persistent Status Bar:**
   - Embedded QWERTY/isomorphic & piano controller with `BaseOctave`, velocity layers, sustain latch, and scale/chord guides. Opening Keys auto-arms QWERTY audition only when no hardware MIDI input is connected (`mz desk --midi-in [SOURCE]`; notes and sustain play the selected track, and unsupported messages such as pitch bend are reported).
   - Persistent status bar showing background job progress, `No audio output` when launched with `--silent`, the store's `Rev N` and pending edit count when space permits, live CPU (last block % and 2 s peak %) / sample rate / underrun readout, an active **`Bounce`** mode/render-progress badge when hearing or rendering a cached bounce, an `Engine ▾` popover (`Playback source: Auto | Live | Bounce`, `Auto-reload`, `Perfect seek`, and `Restart daemon` when the desk manages a daemon for an open project), clickable **`Gates`** and **Diagnostics** pills opening the tabbed **`Diagnostics | Gates`** popover (compile errors and dismissible background job issues on `Diagnostics`; on-demand `Run gates` / `Cancel`, `Stale` notice, pass/warn/fail counts, and click-to-source `DeskGateMetric` rows on `Gates`), and a `?` keyboard shortcuts reference modal.
   - **Recording receipts.** In Library → Renders, find the active bounce and hover over its receipt for the build, rate, scope, source and PCM hashes, mix overrides, fallback warnings and cache decisions. The details belong to the original render even after a cache hit. A bounce without that evidence is marked unverified. A memory-only bounce stays playable until replaced. A progress label of **Plugin stems** refers to the full-piece pass before section playback.
   - **Cached Bounces (`$XDG_CACHE_HOME/mz/bounces/`), `Renders` History, & Prompts:** The Library sidebar toggles between **`Pieces`** and **`Renders`**, listing recent piece and loop bounces with scope, duration, active/loading status, `Cached` hit badges, and `Play` / `Cancel` / `Re-render` / `Retry` actions (`Play` loads and plays the selected cached artifact by identity, arming and seeking loop bounces to their recorded span). Sustained live audio dropouts (`>= 3` underruns in 5 s) surface a non-blocking **`Audio dropouts · Use Bounce | Dismiss`** prompt; editing the mix while hearing a cached bounce surfaces **`Mix edited · Update bounce | Back to live`**.

### Piece Library, Discovery, & Switching

- **Opening targets:** Pass a `.mz` file or playable piece directory to open it directly; pass a workspace directory to open the resizable Library sidebar (`Ctrl+B`, `200–360 px`) on the most recently modified active target.
- **Syntax-only AST discovery & broken rows:** Library discovery probes `.mz` files and directories with a fast syntax-only AST pass (checking `form`, `part`/`track`, and `use` imports without running a full compile), surfacing broken `.mz` files inline with an `err` badge and tooltip reason while full semantic diagnostics run on open. Form-only and container folders group children; `revisions`, `archive`, and `archives` folders are dimmed, sorted after active targets, collapsed by default, and remain searchable.
- **Navigation & search:** Click a chevron (`▸`/`▾`) to expand or collapse without opening; click a row to open a playable target or toggle a folder. Opening the Library drawer via `Ctrl+B` focuses the tree (`↑`/`↓`, `←`/`→`, `Home`/`End`, `Enter`, `Esc`; `Space` stays Play/Pause), and opening a piece returns focus to the stage so transport keys work immediately. Inline tree filtering and `Ctrl+K` share one case-insensitive path-ordered matcher.
- **Gapless sibling/revision switching & session state:** Folder expansion persists across refreshes and transient parse breaks, and opening a target reveals and scrolls to it without clobbering manual cursor movement during an async compile. Switching between sibling mixes or revisions with compatible bar maps keeps the previous piece playing gaplessly under a non-blocking pill, preserves playhead, loop, selection, mix state, and timeline camera, and lets you toggle back with `Ctrl+\``. Incompatible switches reset to bar 1 and pause, and Sketch drafts plus per-piece lane layout remain isolated per target.

### Keyboard Shortcuts

Press `?` in `mz desk` for the live shortcut reference (`keys::SHORTCUT_ENTRIES`):

- **Transport & timeline:** `Space` Play/Pause, `Home`/`End` bar 1 / end, `←`/`→` step 1 bar, `Shift+←`/`→` step 4 bars, `[`/`]` prev/next section, `+`/`−`/`0` zoom, `L` loop, `F` follow playhead.
- **Panels & switching:** `Ctrl+B` Library, `Ctrl+K` Piece Switcher, `Ctrl+\`` toggle previous piece/sibling mix, `Ctrl+1`..`6` toggle `Mix`/`Flow`/`Sketch`/`Keys`/`Source`/`Review` (`Ctrl+4` and `Shift+K` toggle `Keys` even while QWERTY audition is armed), `1` Listen view, `G` jump to selected track in `Source`.
- **Editing, automation, & A/B/X:** `A` toggles automation curves (`A`/`B`/`X` switch render candidates strictly when A/B/X clips are loaded or active), `D` Sketch draw/select mode, `Delete`/`Backspace` delete Sketch selection (`Backspace` drills up in Flow Graph), `Ctrl+Z`/`Ctrl+Shift+Z` Sketch undo/redo, `Ctrl+A` select all in Sketch, `Shift`+drag fine control, `Alt`+drag unsnapped drag.
- **Dismissal (`Esc`):** Stepwise and capped at selection (`close popovers/modals → disarm QWERTY Keys → clear Sketch/Arrangement selection`), never unexpectedly closing the Library drawer, docks, or side rails.

### Headless Visual Verification

Automated checks never open desktop windows or hardware audio devices:

```bash
mz desk <piece_dir> --silent --check-render /tmp/desk_check.png
```

`--check-render` renders on `wgpu` with no software fallback (exiting non-zero without writing a file if GPU rendering or PNG output fails). Valid `--scene <name>` values are `default`, `auto-lanes`, `playing-meters`, `mix-view`, `signal-flow`, `flow-devices`, `signal-flow-graph`, `sketch-keys`, `review-abx`, `source-view`, and `switcher`.

### Live Engine, Telemetry, & Plugin Isolation Scope

- **Offline plugin hosting**. By default the desk attaches to the project's `mz-daemon` or starts one using `$MZ_DAEMON`, a sibling `mz-daemon` executable or `mz-daemon` on `PATH`. Eligible renders of saved source run in supervised daemon workers. For unsaved edits, local overrides and `--no-daemon`, the desk runs the graph locally with a separate `mz plugin-host` child for each external plugin. This protects both sides of A/B, Freeze and Render & Play. A plugin crash or timeout ends the job. CPU profiles include the cost of communicating with plugin hosts.
- **Live playback** runs in a separate worker. The worker opens the audio device, receives MIDI input, owns the active plugins and handles their floating windows. Silent runs use a clocked sink. A plugin fault can interrupt all sound in this engine.
- **Restarting the daemon**. To recover from a stuck or incompatible-build daemon without leaving the desk, the status bar's `Restart daemon` control force-stops whatever daemon listens on the socket (cancelling active daemon jobs, including other clients'), starts a fresh `mz-daemon` for the open project, and reattaches on a background thread (showing `Restarting daemon…` while in progress; offline renders use separate plugin hosts until reattached, and the status line updates to `Started mz-daemon (pid N); ...` or the failure on completion).
### Recover live playback

If sound stops, open **Engine** in the status bar. You can still edit and save. The score, pending changes and review decisions stay in Desk. If cancellation races with the installation of a new graph, Desk stops the worker so it cannot play a different score under the old document. Check the failure message before restarting.

- **Restart engine** restores the last acknowledged source buffers, playhead, loop, mixer and live parameters. The worker checks the dependencies again and reconciles an interrupted absolute edit once. Press Play when ready. Held notes and listening trials never start by themselves.
- **Load current score** starts from the written program. Use it after repairing a failing device or changing the score offline. After two successive startup failures, repair the score before trying again.
- For plugin edits, stop playback and audition, close the floating editor and use **Capture** in the device controls. A capture protects a worker restart during this Desk session. It does not save a preset in the score. Later editor changes can be lost. Desk asks before discarding them. Floating windows require a compatible plugin and display backend. Embedded X11 editors need X11 or XWayland.

A worker on a different device can restore musical time at the new sample rate. Check the device, levels and routing before listening. For a missing or changed dependency, restore it or explicitly load a new program. If only the engine fails, you can keep working offline.

### Identify a channel

Arrangement, Mix and Flow share short labels. For example, `section_1_instrument_02` can appear as **S1 · 02** beside **S1 · 03**. A collapsed group keeps the selected lane visible. In Mix or Flow, press Tab to focus a name and Enter to inspect it. The Inspector shows the full identifier and route for an abbreviated strip. Space still controls playback.

The **Fader** level at the top of the Inspector controls the strip output. **Instrument gain** changes the signal feeding the inserts. **Insert 1 gain** belongs to the first effect, so for an EQ it can change just one band. Drag the control at the stage you want to change.

### Find the line behind a sound

Hold Ctrl (Command on macOS) and click a note in an Arrangement track. **Source** opens at the expression that wrote it. Use **Next**, **Prev** or `G` to follow the calls that returned the pattern, the modifiers applied to it, its placement or override, and the track binding. The numbers beside each step give the line and column. For a chord, step through the notes at that time.

Click a Mix meter to trace the performed notes at the playhead. A rest or a bus takes you to the strip declaration. These links describe the installed score. An older bounce or an external listening candidate can differ from it. Press `G` outside a trace to open the selected track or device. Click a track declaration in Source to select it in the other views.

Click a diagnostic to open its location. A diagnostic from a failed load can open a read-only preview. Opening a preview leaves the last working score, comparison and pending renders in place.

### Check the playback source

Open **Engine** to check what reached the output. **Source** counts score installs in this session. **Rev** counts edits applied in the collaboration store. Saving a file can advance Source without advancing Rev. **Pending** counts edits still waiting to be applied. Check Review for any that failed to audition.

**Last output** follows frames consumed by the device callback. A live graph has its own generation number and seek mode. While a new graph loads or a buffered block finishes, you can still see the previous generation. A crossfade gets its own label. In silent mode Desk makes no claim about device playback.

For a comparison, match the pair number beside **Last output** to the loaded A and B assignments. X stays anonymous. Changing or removing a pending edit clears a comparison against those edits. For a bounce, match its number to the selected recording. The source, revision and pending count beside that recording describe the session when you requested it, even if you open it later from **Renders**.

- **Live playback behavior:** Continuous live parameter moves (desk knobs and faders) glide over 20 ms (`LIVE_PARAM_RAMP_SECONDS`), while scheduled automation is exact at its frame. Per-node CPU meters sample 1 block in 8. Live seeks run in one of two modes (`SeekMode`), switched via the status bar's `Perfect seek` toggle (off at startup, not persisted, kept by the engine across reloads and piece switches):
  - **Pre-roll (default):** Resets every kernel 4 s before the target (`LIVE_PRE_ROLL_SECS`) on a block boundary (or at frame 0 for targets in the first 4 s), chases notes still held along with controllers, pitch bend, and automation in force there, and renders silently to the target. Tails, envelopes, and dynamics settle within the pre-roll while free-running oscillator, noise, and LFO phases start from reset, so playback sounds like playing from the top without being sample-identical. Every seek costs roughly 4 s of rendering anywhere in a piece, nothing is saved while playing, and pieces with hosted external plugins also pre-roll 4 s instead of catching up from frame 0.
  - **Exact (`Perfect seek`):** Sample-identical to playing from the top by restoring the nearest in-memory checkpoint at or before the target, or rendering from frame 0 (pieces with hosted external plugins catch up from frame 0 because plugins cannot snapshot). While playback follows the unmodified score (no live notes, knob gestures, or auditions), the engine targets a checkpoint every 4 s within a 256 MiB per-revision budget, copying numeric kernel state in bulk on up to 8 threads when states total at least 4 MiB into already-mapped buffers (recycled from an evicted checkpoint or prepared off the audio thread as up to one checkpoint's worth of spare buffers outside the budget). Crossing a 4 s boundary marks a save wanted: the producer fills the output ring deeper by the estimated save time (last warm save × 1.5, or ~4 GB/s warm / ~1 GB/s cold before one is timed) up to the ring's 4096 frames and runs the save once the ring holds its usual depth plus that estimate; saves the full ring cannot cover or that wait more than 2 s (half the interval) are skipped (later seeks catch up from an earlier checkpoint, slower but still exact).
  - **Saved cue points (both modes):** For snapshot-capable graphs, the engine saves state at each seek target, pause, and loop start within the same 256 MiB per-revision budget, so loop wraps, resumes and returns to the same cue can restore a saved state directly. Pre-roll mode restores a saved state only if it lies within the 4 s before the target.
  - **Gaps during replay.** A seek can empty the output ring while the engine catches up, even on a native graph. With an external plugin, each Perfect seek loop wrap can require another replay from the beginning. You may hear silence while it runs. For uninterrupted comparisons, audition a cached bounce.
- **Reading xruns.** A sink that asks for 480 frames during playback and receives 240 increments `underrun_count` by one and `missing_frames` by 240. The rest of the buffer plays silence. Totals cover live playback, auditions and bounces for the life of the sink. The recent warning concerns live score playback, where switching to a bounce can help. Startup before the first block, paused transport without an audition, intentional silent frames and unpaced test drains do not count as shortages. The paced silent sink uses the same accounting as the device and never credits a listening trial. Restart both Desk and the daemon after an upgrade so they agree on the `MUZ2TEL3` frame layout.
- **Meter telemetry:** Inside the live engine, the producer publishes complete meter frames into three reusable slots. A slow reader can keep an older frame while new readings replace one another. A separate thread coalesces window redraws. For cross-process monitoring, the worker creates `$XDG_RUNTIME_DIR/mz` (mode `0700`) and acquires an exclusive OFD lock on `$XDG_RUNTIME_DIR/mz/telemetry.shm` to publish 600-byte `ShmTelemetrySnapshot` frames carrying play state, sample rate, position, `underrun_count`, `missing_frames`, `cpu_load_permille`, `peak_load_permille` (highest block load over the last 2 s, `LOAD_PEAK_HOLD`), `skipped_checkpoints` (play-time live checkpoints skipped in the current revision for lack of ring headroom; applies only in `Perfect seek` mode and stays `0` in pre-roll mode), per-strip peaks (up to 64 strips), and master peaks (`mz-daemon` publishes idle frames only when no engine holds the lock; `mz-daemon --status` reports `Live`, `Idle`, or `Stale` along with those fields in JSON). Daemon offline render workers publish progress in a per-job `progress.shm` file in their capture directory, which the desk reads for its status bar.

---

## 2. Unified `.muzdesk/` Collaboration Store

All collaboration artifacts are immutable ULID TOML records under `.muzdesk/` matching `muz-proto`:

| Path | Record Type | Role |
| --- | --- | --- |
| `.muzdesk/notes/<ulid>.toml` | `NoteRecord` | Composer or mix notes anchored to `base_revision`, `section`, `span`, `part_id`, and optional `attached_changes`. |
| `.muzdesk/requests/<ulid>.toml` | `RequestRecord` | Loudness-matched A/B listening checkpoints with `RequestCandidate` audio paths and recommendation flags. |
| `.muzdesk/answers/<ulid>.toml` | `AnswerRecord` | Human listener decision referencing `request_ulid`, `chosen_candidate_id`, and optional comment. |
| `.muzdesk/changes/<ulid>.toml` | `ChangeRecord` | Staged `ParamOverrideOp` and `ScoreOverrideOp` mutations pinned to `base_revision`, `base_tree_digest` (covering only the `.mz` files loaded by `target_file`), optional `target_file`, and `acknowledged_shared_buses`. |
| `.muzdesk/changes/{applied,superseded,discarded}/<ulid>.toml` | `ChangeRecord` | Immutable records moved out of `changes/` once applied, superseded by a newer edit to the same control (`replace`), or withdrawn (`discard`). |

`state.toml` tracks the workspace revision counter and lifecycle sets, `pending.json` journals in-flight commits, and `tmp/` holds atomic-write staging files.

For a preference vote, use `mz request --blind` with a prompt and two or more candidates. Desk hides recommendation badges on that request. A regular request with multiple choices recommends the first by default. Append `:recommended` to any one candidate to pick a different default, or append `:false` to the first to omit the default. For a candidate without an audio path, use an empty field as in `A:First::false`. Candidate IDs must be distinct. Older records with competing recommendations keep their flags on disk and show no badge.

In **Review**, choose a pair, then press Space to play. The two slots always use the A and B keys. For example, when comparing A with C, the B key plays C. The banner shows both assignments. Desk matches the louder recording to the quieter one. It ignores every other file. Export the same span with the same start for both files. Desk converts sample rates and checks duration but cannot detect a shifted start in two files of equal length.

Review → Edits lists the controls in a linked change, the target of a local edit or the bar range and held-note policy of a passage. Read the heading above A/B/X before voting. It identifies the request by number and ID or names the comparison between current source and pending edits. A request without two attached files can still receive an answer. If an attached file is missing, restore it and retry the pair.

**Heard** means the audio output received non-silent samples from that candidate in its own slot. Loading, switching and playing X leave that mark alone. Use **Choose** and **Send answer** to vote for the stored candidate ID. Sending an unheard choice with audio available takes a second press. Blind requests show IDs in place of labels, so choose neutral IDs and a neutral prompt.

**Try ABX** tests whether you can tell the pair apart. Switch between A, B and X at the same playback position. After playing X, guess its identity or use **Reveal X** to skip the guess. **New trial** draws X again. The guess stays local and leaves your preference vote alone.

### Which source files matter

Open Desk on the piece directory or one of its files. A targeted edit checks the files the piece loads, including explicit imports outside the directory. An imported file outside the collaboration root is read-only to that store. A part in a spine project shares the piece's revision and digest. Adding another part changes the digest. Archiving a copy under `revisions/` leaves it alone unless the piece explicitly imports the copy.

The store checks membership and file contents again just before publication. A successful apply publishes the revision last. A command reading through the store lock finishes any interrupted publication before returning. An editor watching raw file renames can see one file change before the next. Use the store snapshot when you need a consistent view.

`mz changes list` checks each pending record against its own target. In JSON, the top-level `tree_digest` is available with `--all` and otherwise null. Full history and project-wide rebase can read the whole collaboration tree.

### When a level is shared

Suppose two tracks use `@ level` and the score says `let level = -6dB`. As you drag the first fader you hear that track move. On release Desk checks which controls would change if it edited the score. While you decide, the mix returns to its previous settings.

- **Only this control** writes a literal on the first track, such as `@ -12dB`. The second track keeps following `level`. Desk offers this choice only when it can verify the local edit.
- **Change all** edits the definition. Check each row before accepting. A control set to `level - 1dB` would move from −7 to −13 dB. A bus that only carries the louder or quieter signal has no control change of its own.
- **Cancel** or Escape leaves the pending mix alone.

The first `mz stage` attempt prints the source line and the linked controls. Repeat the command with `--local` or add the printed `--linked <review-id>`. A shared bus still requires `--acknowledge-bus <bus>`. Apply and rebase check the list and values again. If someone connects a third track to the level, review the new list before staging another edit.

When you stage an edit, the store keeps its reviewed scope in `.muzdesk/state.toml`. Moving a declaration or adding a comment can leave that scope intact. Switching to another reference with the same value, adding an input to a shared bus, or tying a note into a passage changes what you would hear. **Update to current source** and `mz changes rebase` leave the original proposal pending in those cases. Review the proposed edit and the current controls in **Edits**, then audition a fresh edit before applying it. A proposal without a stored preview also needs fresh review if its source has changed. Existing requests and their candidate IDs stay intact.

Desk audition, offline A/B renders and `mz apply` evaluate the same stored edit. Repeating a move on one control supersedes the previous record. Returning to its source value or choosing Discard moves the pending record to `changes/discarded/`. Use `mz changes list --all` to see the history, `mz changes rebase` to update stale edits and `mz changes discard <ulid>` to withdraw one.

---

## 3. Bidirectional Lenses (`Iso`, `Proj`, `Opaque`)

When `mz apply` (or the desk's apply action) writes a `ChangeRecord` back to `.mz` source files, the lens engine classifies every edit statically, recompiles the edited piece to verify that it compiles and produces the staged value, and publishes through the collaboration store. The store preserves file permissions, ownership and extended attributes. It refuses hard-linked targets.

1. **`Iso` (Isomorphic CST Splice):** Direct literal token update for track/bus `gain_db`/`pan` or device parameters (inserting a named argument when omitted), preserving all comments and whitespace (`GetPut` holds). A fader or pan whose level is a plain reference to a literal (`let` or record field in the same file) is edited at that literal; any other computed expression is refused (`ParamNotLiteral`), never replaced with a literal.
   - Desk uses the control's declared unit. Raising `fx.pitch_shift(cents = 0.2st).id("tune")` from 20 to 30 cents writes `0.3st`. With `20c` it writes `30c`. If you started with `fx.pitch_shift().id("tune")`, the new argument goes inside `pitch_shift(...)`. Returning to the original value preserves the original spelling, even when the argument was omitted.
   - Desk follows local bindings, record fields and explicit `.with(...)` arguments to their source. If a calculation supplies the value, the error points to the expression. Edit that expression in the score or give the device an explicit literal control.
   - Guarded by `ControlOwner`: editing a bus fed by more than one track is refused (`LensError::SharedOwnerConflict`) unless acknowledged (`--acknowledge-bus <bus>` on `mz stage`, or via bus-strip editing in `mz desk`).
2. **`Proj` (Scoped Projection Override):** Inserts or updates an `override <section>#<k> / <part> [bars a..b]` block (`PutGet` holds) for quantized score edits (`ScoreOverrideMode::QuantizedScore`; recorded MIDI/audio takes cannot be bound to a part in `.mz` and are refused with `AssetTakeUnsupported`).
   - Desk protects notes held into a new Sketch window. The count shows how many are protected. To attach an edit across them, move the window start or click the count to trim them. Trimming stops the notes at this window’s start and writes `incoming = clip`. A different window starts protected. The language default for a hand-written override is `incoming = ring`.
3. **`Opaque` (Pinned Override):** Verifies the compiled event's `SemanticHash` precondition at apply time (refusing with `OpaquePreconditionFailed` if the source event changed) and flags `needs_generalize` for optional equivalence-checked refactoring.

---

## 4. Multi-Client `mz-daemon` & CAS Fencing

A single `mz-daemon` process per project root serves `mz desk` and concurrent `mz` CLI commands (`apply`, `render`, `check --audio`, `stems`, external `devices inspect`, `changes rebase`) over `$XDG_RUNTIME_DIR/mz/daemon.sock` (protocol v6; lock file `$XDG_RUNTIME_DIR/mz/daemon.lock`, into which the daemon writes its PID on lock acquisition), isolating offline renders and plugin inspections in supervised out-of-process workers.

- **Attach behavior & build mismatch fallback:** Supported CLI commands attach automatically when a daemon serves the project and run in-process otherwise. `--daemon` requires a matching daemon (`E0540` when absent, `E0541` when serving another project); `--no-daemon` forbids attaching (`mz apply --no-daemon` fails with `E0542` if a daemon serves the project, so edit leases cannot be bypassed). Without `--daemon`, `mz render`, `mz stems`, `mz check --audio`, and external `mz devices inspect` fall back to running in-process with a warning when the daemon on the socket speaks another protocol (another build); `--daemon`, `mz apply`, and `mz changes rebase` still fail with `E0545`. Static `mz check` and built-in device inspection never contact a daemon unless `--daemon` is passed.
- **Control & lifecycle (`Status` / `Shutdown` / `mz daemon`):** Protocol v3 includes `Welcome` carrying the daemon's PID, `Status` (reporting PID, protocol version, project root, connected client labels, and active job count), and `Shutdown { force }`. Without `force`, `Shutdown` is refused with `daemon.busy` (listing connected clients) while worker jobs or compiles run; with `force`, running jobs are cancelled (`worker.cancelled`). After accepting `Shutdown`, the daemon stops accepting connections, refuses new jobs (`daemon.shutting_down`), waits up to 10 s for running jobs to finish, removes its socket, and exits. From the CLI, inspect, stop, or replace a daemon with `mz daemon status [--json]`, `mz daemon stop [--force]`, and `mz daemon restart [root] [--force]` (or use `Restart daemon` in `mz desk`'s status bar).
- **Supervised worker errors:** A crashing worker kills only itself and reports `E0545` (`worker.crashed` with stderr tail); timeouts, panics, protocol errors, spawn failures, and client disconnects report typed codes (`worker.timeout`, `worker.panicked`, `worker.protocol`, `worker.spawn`, `worker.cancelled`).
- **Leases & `FencedCommand`:** Client IDs bind to their socket connection via `Hello` (with a client label such as `mz desk (pid N)`); closing the connection releases all of its leases. Edit and transport leases have independent epochs. `StageChange`, `ApplyChange`, and `RebaseChanges` require the edit lease and carry:

```text
(client_id, lease_epoch, expected_revision, op_id)
```

- The daemon commits a receipt in `.muzdesk/operations/` with each successful stage, apply or rebase. The filename encodes the client ID and operation ID. Its SHA-256 digest covers the command independently of lease epoch and expected revision. Retrying the same command after a disconnect or restart returns `FenceVerdict::IdempotentDuplicateIgnored`. Reusing the same IDs for another command returns `fence.op_id_reused`. After a lost response, refresh the change history to find the applied record or its successor. Keep receipts with that history.
- **Lease & Revision Checks:** Stale `lease_epoch` or `expected_revision` values fail cleanly (`FenceError::StaleLeaseEpoch`, `FenceError::StaleRevision`). Notes, requests, and answers are unfenced immutable ULID records.
- **CAS Protection on `mz apply`:** Refuses writes when another client holds an active edit lease (`FenceError::ActiveAgentLease`, naming the holder) or when target `.mz` files changed since `base_tree_digest` (`FenceError::DirtySourceTreeMismatch`), allowing safe `mz changes rebase` before retrying.
- **Shared Vocal Cache & Piece-Local `vocals.json`:** `mz desk` shares the same 48 kHz vocal request builder, `<piece_root>/vocals.json` discovery, and `$MZ_VOCAL_CACHE_DIR` / `$XDG_CACHE_HOME/mz/vocals/` phrase cache as `mz vocals` and `mz render`. On live piece open, `mz desk` assembles any cached external phrases immediately (resampling in memory if hardware audio runs at another sample rate) and uses fast formant previews only for uncached phrases without blocking load or evicting external phrases. An open desk does not watch `vocals.json`, voice prompts or `depends` files. After changing one, synthesize the vocals. Editing the score or reopening the piece only notices the change, and plays the built-in preview until you do. Unfreeze a frozen vocal track first, as it keeps playing its saved take.
