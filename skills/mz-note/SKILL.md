---
name: mz-note
description: Read, triage, and resolve composer and mix notes stored in `.muzdesk/notes/<ulid>.toml` using `mz note`, `mz changes`, `mz check`, `mz render --section`, and CAS-guarded `mz apply`.
---

# `mz-note` — Reading, Triaging, and Answering Studio Notes

Use this skill whenever a `.mz` workspace contains `.muzdesk/notes/<ulid>.toml` entries created from `mz desk` or `mz note`, or when you need to leave an anchored musical note for review.

## Data Model (`.muzdesk/notes/<ulid>.toml`)

Every note is an immutable ULID TOML record (`muz_proto::NoteRecord`) anchored to the workspace revision and optional `FormSpine` location:

```toml
ulid = "01J..."
base_revision = 14
section = "chorus#2"
part_id = "gtr_rhythm"
body = "Tighten strum spread and pull rhythm guitar -1.5 dB under the lead vocal."
attached_changes = ["01J..."]

[span]
start = 15360000
end = 30720000
```

- `section` / `span` (`ScoreTick` at `960,000` PPQ) anchor the note to an exact bar/beat region on `FormSpine`.
- `part_id` scopes the note to a single part when present.
- `attached_changes` references staged `.muzdesk/changes/<ulid>.toml` records (`ChangeRecord`) that can be listed, rebased, discarded, or applied via CAS-guarded `mz apply`.

## Workflow

### 1. Inspect or Record Notes

List notes from the piece directory (pass `--json` for structured output), or record a new note with `--add`:

```bash
mz note
mz note <piece_or_dir>
mz note <piece_or_dir> --json
mz note <piece_or_dir> --add "<note text>" --section chorus#2 --part gtr_rhythm
```

You can also read `.muzdesk/notes/*.toml` directly to inspect `base_revision`, `section`, `part_id`, `span`, and `attached_changes`.

### 2. Triage by Scope and Lens Grade

Group notes before editing `.mz` source files:

1. **Attached `ChangeRecord` (`attached_changes` non-empty):**
   - Inspect staged records and staleness against the current `.mz` tree, or read `.muzdesk/changes/<change_ulid>.toml` directly for `ParamOverrideOp` / `ScoreOverrideOp` mutations, `target_file`, `acknowledged_shared_buses`, and `base_tree_digest` (which covers the `.mz` files the target piece loads):
     ```bash
     mz changes list <piece_dir>
     mz changes list <piece_dir> --all --json
     ```
     Staged records live in `.muzdesk/changes/`; once acted on, the immutable file moves to `changes/applied/`, `changes/superseded/`, or `changes/discarded/`.
   - Apply with CAS protection (`mz apply` attaches to a running `mz-daemon` serving the project automatically, or runs in-process otherwise; pass `--daemon` to require one or `--no-daemon` to forbid it):
     ```bash
     mz apply <change_ulid> --path <piece_dir>
     ```
   - Handle `mz apply` refusals according to their cause:
     - **Lease / fence refusals (`FenceError` / daemon wire codes):**
       - `FenceError::ActiveAgentLease` (`fence.active_agent_lease`): another client holds the daemon's edit lease (the refusal names the holder, e.g. `mz desk (pid N)`). Passing `--no-daemon` while a daemon serves the project is refused with `E0542`. If `mz apply` or `mz changes rebase` fails with `E0545` because a running `mz-daemon` speaks another protocol (from an older build), inspect it with `mz daemon status` and replace it with `mz daemon restart`. Reusing a fenced `op_id` for a different command is refused with `fence.op_id_reused`.
       - `FenceError::DirtySourceTreeMismatch` (`fence.dirty_source_tree_mismatch`) or `FenceError::StaleRevision` (`fence.stale_revision`): the target `.mz` files changed since `base_tree_digest` or the store revision advanced. Run `mz changes rebase <piece_dir>`. Review each conflict before staging a replacement, or withdraw a record with `mz changes discard <change_ulid> --path <piece_dir>`.
     - **Store & lens refusals (`StoreError` / `LensEditError` / `LensError`):**
       - `store.not_staged`, `store.superseded`, `store.discarded`: the record is no longer staged.
       - `store.param_anchor` (`LensEditError`): e.g. `StaleFromValue` (source value differs from staged `from_value`), `ParamNotLiteral` (a fader, pan, or parameter is a computed expression rather than a literal or plain reference to a literal — edit by hand), `ParamNotInvertible`, `ParamNotInsertable`, `NodeNotFound` / `DeviceNotFound` / `ParamNotFound`, or `LensError::SharedOwnerConflict` (bus fed by more than one track without `--acknowledge-bus <bus>`).
       - `store.score_anchor` (`LensEditError`): e.g. `LensError::CrossingSustainAmbiguity` (notes sustain into the edited bars when the change forbids crossing sustains), `OpaquePreconditionFailed` (a hydrated source event no longer matches its `SemanticHash`), `SpanNotBarAligned`, `OverlappingNotes`, or `MeterChangeInSpan`.
       - `store.base_compile` / `store.edited_compile`: the piece does not compile before or after the edit (nothing is written).
       - `store.hard_linked` / `store.xattr`: the target file has multiple hard links or its xattrs could not be preserved (nothing is written).
   - Check the resulting lens grade:
     - `Iso`: in-place CST token splice preserving comments and formatting (including editing a literal referenced by a plain `let` or record field).
     - `Proj`: scoped `override <section>#<k> / <part> [bars a..b]` block inserted or updated.
     - `Opaque`: `SemanticHash`-guarded override flagged `needs_generalize` when a generative rule cannot invert directly (verified at apply time without inserting comment markers into `.mz` source).

2. **Prose Note Targeting a Single Part (`part_id` set):**
   - Thanks to spine-first modularity, edit only the relevant part file (or `override` block) and verify in isolation:
     ```bash
     mz check <part>.mz
     mz fmt --check <part>.mz
     ```

3. **Arrangement, Harmony, or Mix-Bus Note (`part_id` absent or shared bus):**
   - Check `ControlOwner` before modifying shared buses (`band_bus`, `drums_bus`, `master`) so unrelated tracks are not disturbed unexpectedly. When staging a parameter edit on a shared bus via `mz stage`, pass `--acknowledge-bus <bus>` explicitly:
     ```bash
     mz stage <piece_dir> --summary "<summary>" --node <bus> --param gain_db \
       --from -1.0 --to -2.0 --acknowledge-bus <bus>
     ```
   - Run full piece static and acoustic verification after edits:
     ```bash
     mz check <piece_dir>
     mz check --audio <piece_dir> --section <section>
     ```

### 3. Verify and Close the Loop

1. Render the affected section (exact mode, never `--preview`):
   ```bash
   mz render <piece_dir> --section <section> -o /tmp/verify_<section>.wav
   ```
2. Run `mz check --audio <piece_dir> --section <section>` and inspect the in-scope rules and master measurements. Resolve unverified inputs. Run a full `mz check --audio <piece_dir>` for full-piece limits.
3. If the change involves a subjective creative trade-off (such as voicings, tone balance, or vocal phrasing), create an A/B listening checkpoint via `mz-request` rather than guessing.
4. Record a concise response note (`mz note <piece_dir> --add "<summary>" [--section <section>] [--part <part>]`) or summarize the applied revision, affected sections, and check deltas back to the composer.

## Rules

- Never hand-edit or delete immutable `.muzdesk/notes/<ulid>.toml` or `.muzdesk/changes/*.toml` files; use `mz note`, `mz stage`, `mz changes rebase|discard`, and `mz apply`.
- Keep `.mz` edits idiomatic (`std/` policies and `override` blocks rather than copy-paste scores).
- Never commit generated WAV/PNG verification artifacts into the repository.
