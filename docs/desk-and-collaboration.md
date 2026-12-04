# `mz desk` & Multi-Client Collaboration Reference

`mz desk` is a native GPU studio companion (`rune` + `wgpu`) that edits `.mz` pieces non-destructively through bidirectional lenses, shares a single lease-fenced `mz-daemon` with CLI invocations, and persists studio collaboration records in `.muzdesk/`.

---

## 1. `mz desk` Workspace Layout

1. **Top Transport & Revision Bar:**
   - Displays `piece_name`, `bar:beat` + `Seconds` readout, active `Meter` & `Tempo` badge, workspace revision / lease epoch, `silent (no audio)` indicator when launched with `--silent`, and the A/B/X blind listening switcher.
2. **Main Center Workspace:**
   - **`FormSpine` Arrangement Timeline:** Section markers, chord ruler (`ChordSpec`), per-track lanes, and real-time peak meters read lock-free from `ShmTelemetrySnapshot`.
   - **Harmonic Sketch Roll (`muz-sketch`):** Switchable `Chromatic`, `ScaleDegree`, and `ChordDegree` coordinate spaces resolved directly from `FormSpine::key` and `FormSpine::chord_at`, with `ScoreTick` grid snapping and incoming-sustain boundary indicators.
   - **Signal-Flow & Channel-Strip Mixer Dock:** Generated directly from `DeviceSpec` (`ParamScale`, `automatable`, `per_voice`), showing per-strip M/S/Pan faders and `RenderHorizon` badges (`ExactCheckpoint`, `OpaqueCachedStem`).
3. **Right Collaboration & CST Inspector Rail:**
   - Displays active `.muzdesk/{notes,requests,changes}` cards, lens grade badges (`Iso`, `Proj`, `Opaque`), and live CST diff previews before applying.
4. **Bottom Virtual Keyboard Strip (`muz-kb`):**
   - Embedded QWERTY/isomorphic & piano controller with `BaseOctave`, velocity layers, sustain latch, and chord-degree mode.

### Headless Visual Verification

Automated checks never open desktop windows or hardware audio devices:

```bash
mz desk <piece_dir> --silent --check-render /tmp/desk_check.png
```

---

## 2. Unified `.muzdesk/` Collaboration Store

All collaboration artifacts are immutable ULID TOML records under `.muzdesk/` matching `muz-proto`:

| Directory | Record Type | Role |
| --- | --- | --- |
| `.muzdesk/notes/<ulid>.toml` | `NoteRecord` | Composer or mix notes anchored to `base_revision`, `section`, `span`, `part_id`, and optional `attached_changes`. |
| `.muzdesk/requests/<ulid>.toml` | `RequestRecord` | Loudness-matched A/B listening checkpoints with `RequestCandidate` audio paths and recommendation flags. |
| `.muzdesk/answers/<ulid>.toml` | `AnswerRecord` | Human listener decision referencing `request_ulid`, `chosen_candidate_id`, and optional comment. |
| `.muzdesk/changes/<ulid>.toml` | `ChangeRecord` | Staged `ParamOverrideOp` and `ScoreOverrideOp` mutations pinned to `base_revision` and `base_tree_digest`. |

Live audition in `mz desk`, offline A/B renders, and `mz apply <ulid>` all evaluate the exact same `ChangeRecord` through the compiler pipeline.

---

## 3. Bidirectional Lenses (`Iso`, `Proj`, `Opaque`)

When `mz apply` writes a `ChangeRecord` back to `.mz` source files, the lens engine classifies every edit statically:

1. **`Iso` (Isomorphic CST Splice):** Direct literal token update (such as a track gain or parameter value) preserving all comments and whitespace (`GetPut` holds).
2. **`Proj` (Scoped Projection Override):** Inserts or updates an `override <section>#<k> / <part> [bars a..b]` block (`PutGet` holds).
   - Guarded by `BoundaryPolicy`: defaults to `ForbidCrossingSustains` (`LensError::CrossingSustainAmbiguity`) unless explicitly clipped (`ClipIncomingSustainsAtStart`).
   - Guarded by `ControlOwner`: rejects unacknowledged edits on shared buses (`LensError::SharedOwnerConflict`).
   - Quantized sketches emit `score { ... }` overrides (`QuantizedScore`); unquantized live takes bind module-header `.mid`/`.wv` `asset` declarations (`AssetMidiTake` / `AssetAudioTake`).
3. **`Opaque` (Pinned Override):** Pins a `SemanticHash`-checked override when a generative rule cannot invert automatically, marking `needs_generalize` for optional equivalence-checked refactoring.

---

## 4. Multi-Client `mz-daemon` & CAS Fencing

A single `mz-daemon` process serves `mz desk` and concurrent `mz` CLI commands over `$XDG_RUNTIME_DIR/mz/daemon.sock`, isolating offline renders and plugin scans in supervised out-of-process workers.

Every mutating or transport command carries a `FencedCommand`:

```text
(client_id, lease_epoch, expected_revision, op_id)
```

- **Idempotency:** Retried commands with an already-retired `op_id` return `FenceVerdict::IdempotentDuplicateIgnored`.
- **Lease & Revision Checks:** Stale `lease_epoch` or `expected_revision` values fail cleanly (`FenceError::StaleLeaseEpoch`, `FenceError::StaleRevision`).
- **CAS Protection on `mz apply`:** Refuses writes when another client holds an active edit lease (`FenceError::ActiveAgentLease`) or when target `.mz` files changed since `base_tree_digest` (`FenceError::DirtySourceTreeMismatch`), allowing safe `rebase` before retrying.
- **Shared Vocal Cache & Piece-Local `vocals.json`:** `mz desk` shares the exact same 48 kHz vocal request builder, `<piece_root>/vocals.json` discovery, and `$MZ_VOCAL_CACHE_DIR` / `$XDG_CACHE_HOME/mz/vocals/` phrase cache as `mz vocals` and `mz render`. On live piece open, `mz desk` immediately assembles any cached external phrases (resampling in memory if hardware audio runs at another sample rate) and uses fast formant previews only for uncached phrases without blocking load or evicting external phrases.
