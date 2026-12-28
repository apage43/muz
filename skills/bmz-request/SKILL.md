---
name: bmz-request
description: Create BMZ listening checkpoints, protect a blind comparison, read the listener's decision and publish only an approved receipt-bound change.
---

# bmz-request · Ask one listening question

Work from the writable project root. Set `CHANGE` to the reviewed stage ID from **bmz-note**. Use a new private directory for every request. The following paths are relative to the project so Desk can reopen them; exclude them from version control. Render identical windows and rate, no preview, no silent substitution. Do not replace previously reviewed files.

```sh
mkdir -m 700 audition
bmz render . --section 'refrain#2' --receipt -o audition/saved.wav --json
bmz render . --section 'refrain#2' --change "$CHANGE" --receipt -o audition/trial.wav --json
bmz request . --blind --prompt 'Which balance makes the reply easier to follow?' --candidate A:First:audition/saved.wav --candidate B:Second:audition/trial.wav --json
```

Inspect `aligned`, `request` and `files` on the blind listening invitation. Send only its neutral files and the question to the listener. Keep raw renders, private order, labels, measurements and recommendation hidden until the vote. Never assume that public file 2 is private candidate B. Leave the WAVs and sidecars unchanged. A duration match alone does not prove alignment. Do not bypass a failed receipt check: explicit `--unverified` is for acknowledged foreign recordings, not for certifying them.

For a non-blind decision, use `--prompt` alone for a free response or repeat `--candidate ID:LABEL[:WAV][:recommended|false]` for distinct alternatives. Avoid colons in labels and paths. `--recommend ID` can explain a preferred engineering option; don't combine competing recommendations. Keep the question neutral when blind. In Desk, Review → Listen can switch a chosen pair at the same position with matched gain; an X guess is local, never a vote.

```sh
bmz request . --json
```

Match `answers[].request_ulid` to the request. A comment without `chosen_candidate_id` is not a decision. Only the listener or an operator explicitly relaying their words should use `bmz request . --answer ID --pick NUMBER --comment TEXT` (public one-based file number for blind, candidate ID otherwise). A comment alone is valid. Never manufacture a vote or infer listening from command success.

**Only after approval**, map the public number through the private `.bmz/listen-ID.json` order (`order[number - 1].name`). If A won, retain the saved mix unless otherwise directed. If B won, check the other affected passages and the full mix. A vote for one loop is not approval for a level change everywhere. Use a reviewed full render or obtain **explicit approval for the wider impact** before using the following section-based command. Never use a matched listening copy for publication:

```sh
bmz apply "$CHANGE" --path . --as-reviewed audition/trial.wav.receipt.json --acknowledge-whole-piece --json
bmz changes list . --all --json
bmz check . --audio --json
```

On refusal inspect the current source, ownership and audio evidence. Never swap in another receipt. Re-render and request a new decision if the audible proposal changed. Check formatting separately with `bmz fmt --check .`; don't reformat unrelated work as part of publishing the choice.
