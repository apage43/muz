# Moving Desk playback into a supervised engine

The control protocol and recovery tests are in place. Interactive playback still hosts plugins inside Desk. The remaining work moves those instances into a long-lived child and verifies the behavior against the current engine. Retire this plan and its index entry when the process checks pass.

## Ownership

| Owner | Keeps | After an engine fault |
|---|---|---|
| Desk | Source buffers, unsaved edits, pending changes, selections, notes, answers and the last acknowledged playback state | Keep the document open and editable. Stop indicating playback. Identify the failed operation and plugin when known. Offer an explicit restart or a repaired program. |
| Daemon | Client binding, transport lease, engine generation, process handle and watchdog | Fence the failed generation. Terminate and reap the child. Require a fresh connection and lease after daemon loss. |
| Live engine | Device, output clock, transport, hardware MIDI timing, graph, plugin instances and floating editors | End the session together. A replacement starts stopped. |
| Offline worker | One saved or unsaved render, inspection or profiling job | Return a typed failure to the requesting client. |

Detached Desk uses the same child protocol with a local supervisor. Neither launch policy loads external plugins into the UI or daemon. The engine owns its PCM ring and writes directly to the sink. Control messages carry score text, state and references to prepared assets. There is no audio-block IPC. A fault can interrupt all sound. Per-plugin process isolation would require a different audio transport.

## Command and recovery contract

[Wire types](../crates/muz-proto/src/live.rs) and [control state](../crates/muz-workspace/src/live.rs) share one ordered command stream per transport owner. A generation identifies one child lifetime. Assign it independently of the daemon's lease counter so restarting the daemon cannot reactivate old control traffic.

1. Bind the connection to the client and current transport lease. Start a fresh generation. Match all three values before accepting control, acknowledgements or progress.
2. Send one command at a time. A command names the sequence within the generation, the operation ID across retries, the document revision and the program targeted by its node addresses. The first sequence is one. An install introduces a higher program ID, including for a new audition of the same revision. Check controls against the active graph before applying them.
3. Acknowledge an install only once the graph is active. The worker reports the installed program and the most recent program actually delivered by the sink separately. The first block of a crossfade can still contain the earlier graph. A retry of the same command gets the cached reply. Refuse gaps, conflicts, stale revisions and retired addresses.
4. Publish progress with the current generation, the last completed sequence and an increasing serial. Use exact output frames at the original rate and the corresponding score tick at a new rate. Progress during a pending command cannot extend its deadline. Reject stale replies and progress before updating the playhead or watchdog.
5. On timeout, death, device loss or loss of the supervisor, invalidate the generation and release its resources. Preserve the last acknowledged state and any interrupted absolute edit. Play, note gestures, editor operations and saves cannot be replayed automatically.
6. On an explicit restart, restore the acknowledged program stopped using operation zero. Then reconcile the interrupted edit once under its original operation ID. Resume audio only on a new play request. Two successive failures without completing recovery require an explicit replacement program. Never silently bypass a failing plugin.

The [compiler image](../crates/muz-score/src/compiler/image.rs) carries source buffers in their captured project context, including resolved imports, sibling routes and implicit spines. The worker checks the image and compiles it in memory. It must also verify external dependencies against the program it is restoring. A path to a mutable score is insufficient. Restore loop bounds and mode, seek policy, mixer overrides, muted edges and score mutes, then live parameters for the same program.

For plugin state, close the floating editor, stop transport and quiesce processing before calling the host's state API on the owning thread. Accept a capture only after the host returns the complete bytes. Record the operation and plugin fingerprint. A capture supersedes earlier live controls for that instance. Reapply newer absolute parameter moves after loading the capture. Mark opaque changes as dirty as soon as an editor can change them. A dirty instance requires explicit agreement to lose changes newer than its last capture. If no capture exists, identify the original authored state as the only available starting point.

## Process work and verification

- Launch and supervise the worker through the daemon or the local launcher. Close inherited descriptors, enforce command and heartbeat deadlines, and stop the child on control disconnect. Retain the silent sink and headless scenes.
- Make the worker the telemetry publisher. Include its generation in the shared region. Readers must match both ownership and generation before consuming a frame. Keep device callbacks and producer deadlines independent of control IPC.
- Route live moves, graph swaps, MIDI, state capture and floating editors to the worker. Keep third-party code in supervised processes for offline work too, including unsaved previews and freezes.
- Repeat the [fake-engine traces](../crates/muz-workspace/src/live/tests.rs) against real child processes. Kill and stall a synthetic plugin, close an editor, simulate a lost device, restart the daemon and shut down cleanly. Check that editing, saving and collaboration decisions survive. Compare recovered position, seeks, parameter ramps and rendered samples against the original engine. Keep physical-device and host checks separate.
