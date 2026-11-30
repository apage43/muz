---
name: mz-note
description: Read, triage, and resolve composer and mix notes stored in `.muzdesk/notes/<ulid>.toml` using `mz note`, `mz check`, `mz render --section`, and CAS-guarded `mz apply`.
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
- `attached_changes` references staged `.muzdesk/changes/<ulid>.toml` records (`ChangeRecord`) that can be previewed or applied via CAS-guarded `mz apply`.

## Workflow

### 1. Inspect Open Notes

List or inspect notes from the piece directory:

```bash
mz note
mz note <piece_or_dir>
```

You can also read `.muzdesk/notes/*.toml` directly to inspect `base_revision`, `section`, `part_id`, `span`, and `attached_changes`.

### 2. Triage by Scope and Lens Grade

Group notes before editing `.mz` source files:

1. **Attached `ChangeRecord` (`attached_changes` non-empty):**
   - Inspect `.muzdesk/changes/<change_ulid>.toml` to see the exact `ParamOverrideOp` or `ScoreOverrideOp` mutations and `base_tree_digest`.
   - Verify the target `.mz` file is clean, then apply with CAS protection:
     ```bash
     mz apply <change_ulid>
     ```
   - `mz apply` refuses with `FenceError::ActiveAgentLease` if another client holds an edit lease, or `FenceError::DirtySourceTreeMismatch` if `.mz` files changed since `base_tree_digest` (rebase or re-stage before retrying).
   - Check the resulting lens grade:
     - `Iso`: in-place CST token splice preserving all comments and formatting.
     - `Proj`: scoped `override <section>#<k> / <part> [bars a..b]` block inserted or updated.
     - `Opaque`: `SemanticHash`-guarded override flagged `needs_generalize` when a generative rule cannot invert directly.

2. **Prose Note Targeting a Single Part (`part_id` set):**
   - Thanks to spine-first modularity, edit only the relevant part file (or `override` block) and verify in isolation:
     ```bash
     mz check <part>.mz
     mz fmt --check <part>.mz
     ```

3. **Arrangement, Harmony, or Mix-Bus Note (`part_id` absent or shared bus):**
   - Check `ControlOwner` before modifying shared buses (`band_bus`, `drums_bus`, `master`) so unrelated tracks are not disturbed unexpectedly.
   - Run full piece static and acoustic verification after edits:
     ```bash
     mz check <piece_dir>
     mz check --audio <piece_dir> --section <section>
     ```

### 3. Verify and Close the Loop

1. Render the affected section (never use `--preview` for acoustic check verification):
   ```bash
   mz render <piece_dir> --section <section> -o /tmp/verify_<section>.wav
   ```
2. Run `mz check --audio <piece_dir> --section <section>` and confirm all loudness, true-peak, prosody, monophonic, and balance checks pass.
3. If the change involves a subjective creative trade-off (such as voicings, tone balance, or vocal phrasing), create a loudness-matched A/B checkpoint via `mz-request` rather than guessing.
4. Record a concise response note or summarize the applied revision, affected sections, and check deltas back to the composer.

## Rules

- Never hand-edit or delete immutable `.muzdesk/notes/<ulid>.toml` history files; append new notes or apply changes through `mz apply`.
- Keep `.mz` edits idiomatic (`std/` policies and `override` blocks rather than sprawling copy-paste scores).
- Never commit generated WAV/PNG verification artifacts into the repository.
