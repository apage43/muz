---
name: bmz-note
description: Triage anchored BMZ composer feedback, trace a passage, stage a scoped proposal and respond without rewriting review history.
---

# bmz-note · Follow a note to the music

Use a writable piece directory. The example is a clean copy of `examples/decision`; substitute the actual part, track, occurrence and values for another piece. First list the feedback and open proposals, including closed and stale history:

```sh
bmz note . --json
bmz changes list . --all --json
bmz trace . --node reed --section 'refrain#2' --event 0 --json
```

Compare the note's revision, `target_file`, `part_id`, `section`, `span` and `attached_changes` to the current project. Read `span.unit`: imported notes and Sketch attachments use score **ticks**. For a new CLI note, `--span` takes absolute half-open **frames at 48 kHz**, not ticks or offsets relative to the section. Use `trace.start` and `trace.end` for this event. Inspect attached changes before creating another. A stale location or superseded proposal needs a fresh review, not an automatic transplant.

If the request is for this track's level only, stage a local proposal. This affects every occurrence of that track. A request about only one entrance may need automation or a scoped Sketch rewrite instead.

```sh
bmz stage . --node reed --param gain_db --from=-12 --to=-9 --local --summary 'Lift the reply' --json
```

Read `impact` and put the returned `change` in `CHANGE`. For a shared binding, omit scope to inspect ambiguity before choosing `--local` or `--linked --review-id ID`. Review every owner and input before using `--acknowledge-bus BUS`. Never force a calculated value back into a literal. For the example, the traced entrance spans 384000:408000; replace these bounds for any other source.

```sh
bmz changes preview . --change "$CHANGE" --json
bmz note . --add 'Review the level at the second entrance' --section 'refrain#2' --part reed_line --target spine.mz --span 384000:408000 --attach "$CHANGE" --json
bmz check . --change "$CHANGE" --json
```

For prose-only feedback, leave off `--attach`. Recheck affected parts alone, then the full piece. Use **bmz-ab** and **bmz-request** for audible review. If a reviewed base moved, inspect `bmz changes rebase . --change "$CHANGE" --json`, resolve conflicts and audition the new proposal. `bmz changes discard "$CHANGE" --path .` withdraws a draft only when authorized. A lease conflict is a reason to coordinate with the owner, never to bypass it.

After publication, reopen with `bmz eval . --json`, verify the actual revision and append a short response note with the original scope, outcome and unresolved risks. Never edit or delete immutable `.bmz` history. For a lost response retry the exact mutation with the same previously supplied `--op-id`, not a newly generated operation.
