---
name: bmz-ab
description: Compare BMZ saved and staged passages with aligned acoustic baselines, exact stem-null checks and a blind listening handoff.
---

# bmz-ab · Compare a change without moving the goalposts

Work in a writable copy. Set `CHANGE` to a reviewed draft; the example uses **bmz-note**. List resource gaps before invoking external processors. Keep measurements private and choose fresh output names. For a comparison keep the same revision, occurrence, frame window, rate, player and voice policy. First take an exact baseline, then evaluate the proposal without applying it:

```sh
bmz check . --inventory --json
bmz check . --audio --section 'refrain#2' --save-baseline before.json --json
bmz check . --audio --section 'refrain#2' --baseline before.json --change "$CHANGE" --json
bmz stems . --only reed,air --section 'refrain#2' --format wav -o before-stems --json
```

`--json` on `check` emits an array; `before.json` is a baseline object with `metrics`. Match `target`, `gate_id`, section and `analysis` identity. Report **metric | target | saved | trial | baseline_delta | status**, including `telemetry.lufs`, `telemetry.true_peak_dbtp` and relevant LTAS bands. A null delta means not comparable. `Measured` is not a pass limit. Account for `Warned` and `Unverified` even after exit 0. A failed gate exits 1; inspect the rows before continuing. Recheck the whole mix for full-scope rules.

For `Skipped`, read `detail.Skipped` and run the required scope. For an opaque or nondeterministic processor, keep a single `bmz render . --receipt -o take.wav` and use `bmz measure take.wav --section 'refrain#2' --window intro=0:48000 --json` for multiple windows on that same print. Record the file and receipt hashes. These master observations are not a recheck of isolated tracks. Leave `--profile` off for review: it bypasses cached audio, and the receipt lists `profile` in `review_reasons`.

## When the intention is no audible change

Use a fresh copy with a declared rule (before capturing the reference), e.g. `check reed: stem_null(< -100dB, scope = "refrain#2")`. Capture the reference with the stems command above. A track produces `reed.wav`; a bus produces `bus_air.wav`. For a master rule, use `bmz render . --section 'refrain#2' -o reference.wav`. After a supposedly neutral edit:

```sh
bmz check . --section 'refrain#2' --reference reed=before-stems/reed.wav --json
```

Use one `--reference TARGET=WAV` per declared target, 48 kHz stereo for exactly the same frames. This measures stereo residual RMS in dBFS. Without a reference the rule is unverified; wrong lengths fail. For bit equality compare decoded samples, not a threshold. A level change is expected to fail a tight null and is not a neutral refactor.

For an intended audible difference, use **bmz-request** for an aligned blind comparison. Match only the chosen pair by attenuating the louder listening copy and retain the originals. Never use `--preview` for either nulls or votes. `--fresh` bypasses stem reads, `--fresh-vocals` regenerates phrases; exercise them deliberately, not as an assumption that a third-party device is repeatable. Disclose opaque processors, preview voices, lost events, clipping and missing assets. Do not certify a different take or a fallback singer.
