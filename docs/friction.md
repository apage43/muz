# Composer friction · reporting and live log

Record anything that makes an ordinary musical task brittle or hard to express, even if you found a workaround. Leave performance feedback for a particular piece with `bmz note`. Report a reusable obstacle separately: maintainers keep this log in `docs/friction.md`, the source for `bmz docs friction`.

## Reproduce without identifying a work

1. State the musical intent and shape: meter, number of players, placement or route, and what the listener needs to judge. Strip titles, names, lyrics, prompts, local paths, recordings, private presets and identifiers. Never attach the project store or raw `eval` output.
2. Reduce to a newly written synthetic bar or two using built-ins. Include the build, command, relevant units and exact window. Give expected and observed behaviour separately. For sound, specify the onset, rate, block size and measurement or listening method; do not commit generated media.
3. Explain the workaround, its cost and the acceptance test. First look for an existing idiom in `bmz docs fields` and `bmz docs std`. Put reusable musical policy in an editable module; change a primitive only if the language or engine cannot express the intent. A diagnostic or better example may suffice.
4. Before closing, reproduce the reduced case, add a focused regression where appropriate, check affected consumers and listen if the result is audible. Update the offline example or guidance and remove the resolved entry in the same change. Never promote an unverified listening claim into a pass.

## Active friction log

No open entries. See `bmz docs check` for the approval rules when comparing one passage of a wider edit.
