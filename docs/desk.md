# Desk and collaboration

Use the full installation for live work. Launch `bmz desk PATH` for an existing piece or `bmz desk --library --root DIRECTORY` to browse. For the walkthrough below, copy the **contents** of `share/bmz/examples/decision` into a new writable directory, change into it and run `bmz desk . --patch`. The two tracks share the same gain; the Air bus affects both even after detaching one fader.

Library opens without loading a score. **Enter** opens the highlighted item, **Ctrl+K** searches all folders, and **Ctrl+backtick** returns to the previous piece.

**Folders** and **Quick switch** check for changes every two seconds while you browse. Click **Refresh** or press **F5** to rescan immediately, including while typing a search. Refresh updates the list without opening a score or interrupting playback.

Choose **Go to** (**Ctrl+P**) to find a destination or command in the current view. Type a bar or section to seek, or search for a track, bus, device or view without moving the playhead. Try **Fit whole piece** in Arrange. **Up/Down** moves through results, **Enter** chooses one and **Esc** cancels. Hover over a toolbar icon for its action and shortcut.

In **Library** and **Mix → Strips**, drag the divider to resize the preview or device panel, or use **Ctrl+[** and **Ctrl+]**. Click the arrow or press **F6** to hide or restore it. The device panel starts hidden in a narrow window to leave more room for meters. Desk remembers each panel’s width and visibility separately across launches.

Live seeks are instant: Desk starts at the cue, even on a loop restart. It picks up held notes, controllers and automation at that point without playing through the earlier bars. A held chord may sound a fresh attack, and the previous bar’s reverb may be missing. Hosted plug-ins can still take time to load and compensate for latency.

To hear how the music carries into the cue, start a few bars earlier or make an exact bounce in **8 Record** (**J** for the loop, **W** for the whole piece). Select the take and press **K** to hear it. Seeking in a pinned take plays the recorded audio.

In **Arrange**, **[** and **]** follow the playhead, not the selected event. **B** toggles a section loop. **Ctrl+G** opens grouping, **Alt+S** opens sorting, **Ctrl+Page Up/Down** browses the tracks, and **Z** reveals your selection again. Click **Level** in the selection strip or press **F4** for the audition fader, revert and local or linked review. **−** and **+** adjust the level even with the fader closed.

**Structure** shows where written parts play. Hover a region to find other uses of that definition. Click its header to select it, or use **comma** and **period** to step through the selected track’s regions. Double-click the header or press **T** on a selection to read its source. For an override, choose **Base part** in Source to see what it replaced. Click a note instead to inspect the event.

Press **X** or click **Structure** above the tracks to switch to **Performance**. This hides the regions without moving your view, changing your selection or interrupting playback. Repeat to switch back.

Use **Rows − / +** or **Ctrl+Down / Up** to resize all tracks. For one track, drag the double line under its name or click the vertical arrows beside its output to enlarge it and click again to restore. **Shift+Z** toggles the selected track; **Shift+Up / Down** adjusts it in smaller steps. The middle **Rows** button or **Shift+R** restores automatic heights.

In **Mix**, **M** mutes the selected strip and **Alt+S** solos it. Check the strip’s **In mix**, **Muted**, **Solo** or **Out of mix** state separately from the cyan selection.

Desk and the shell share source, notes, requests, answers and pending changes. A loop sets the audition window, not the edit scope. Keep the original recording, review the diff and resolve ownership before applying. `bmz docs skills` gives the corresponding shell workflows and receipt checks. If an anchor no longer fits, keep the draft rather than silently moving the edit to a new note.

In **Review → Edits**, **C** compares the selected occurrence. After both sides have played, **Shift+A** (Apply to whole piece) explicitly approves a wider edit. A section loop never limits a mixer move to those bars. A pinned passage can also affect a part that reuses it elsewhere. Use **A** for a change confined to the reviewed occurrence. If a Sketch edit pins another occurrence, compare that one first. For a batch covering several pinned passages, review a full render in the shell.
