# Desk and collaboration

Use the full installation for live work. Launch `bmz desk PATH` for an existing piece or `bmz desk --library --root DIRECTORY` to browse. For the walkthrough below, copy the **contents** of `share/bmz/examples/decision` into a new writable directory, change into it and run `bmz desk . --patch`. The two tracks share the same gain; the Air bus affects both even after detaching one fader.

Library opens without loading a score. **Enter** opens the highlighted item, **Ctrl+K** searches all folders, and **Ctrl+backtick** returns to the previous piece. To move inside the open piece, choose **Go to** (**Ctrl+P**). Enter a bar number or a section to seek, or search for a track, bus, device or view to change the selection without moving the playhead. **Esc** cancels.

Live seeks are instant: Desk starts at the cue, even on a loop restart. It picks up held notes, controllers and automation at that point without playing through the earlier bars. A held chord may sound a fresh attack, and the previous bar’s reverb may be missing. Hosted plug-ins can still take time to load and compensate for latency.

To hear how the music carries into the cue, start a few bars earlier or make an exact bounce in **8 Record** (**J** for the loop, **W** for the whole piece). Select the take and press **K** to hear it. Seeking in a pinned take plays the recorded audio.

In Arrange, **[** and **]** follow the playhead, not the selected event. **B** toggles a section loop. **Ctrl+G** opens grouping, **Ctrl+Page Up/Down** browses the tracks, and **Z** reveals your selection again. In Mix, **M** mutes the selected strip and **Alt+S** solos it. Check the strip’s **In mix**, **Muted**, **Solo** or **Out of mix** state separately from the blue selection.

Desk and the shell share source, notes, requests, answers and pending changes. A loop sets the audition window, not the edit scope. Keep the original recording, review the diff and resolve ownership before applying. `bmz docs skills` gives the corresponding shell workflows and receipt checks. If an anchor no longer fits, keep the draft rather than silently moving the edit to a new note.

In **Review → Edits**, **C** compares the selected occurrence. After both sides have played, **Shift+A** (Apply to whole piece) explicitly approves a wider edit. A section loop never limits a mixer move to those bars. A pinned passage can also affect a part that reuses it elsewhere. Use **A** for a change confined to the reviewed occurrence. If a Sketch edit pins another occurrence, compare that one first. For a batch covering several pinned passages, review a full render in the shell.
