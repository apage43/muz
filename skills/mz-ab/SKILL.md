---
name: mz-ab
description: Run deterministic stem-null checks (`--reference`), section LUFS/LTAS/true-peak delta tables, and blind A/B verification using `mz check --audio`, `mz render --section`, and `mz stems`.
---

# `mz-ab` — Stem-Null, Delta Tables, and Blind A/B Verification

Use this skill to verify that refactors, synthesis swaps, mix adjustments, or interchange exports preserve musical integrity and hit quantitative targets without regressions.

## Verification Modes

### 1. Quantitative Verification (`mz check` / `mz check --audio`)

Run static `check` rules, or both static and rendered 48 kHz acoustic `check` rules (optionally scoped to one section, compared against a saved metric baseline, or nulled against a reference WAV):

```bash
mz check <piece_or_dir>
mz check --audio <piece_or_dir>
mz check --audio <piece_or_dir> --section chorus#2
mz check --audio <piece_or_dir> --reference master=/tmp/base_master.wav
```

Read the `status` field in `--json`. A `Measured` row gives a value without a threshold. `Unverified` means an input was missing. Check both before signing off, even on exit 0. The master measurements include `telemetry.lufs` and `telemetry.true_peak_dbtp`. Add rules in the score to enforce limits.

- **Static (`mz check`):**
  - `check <bool_expr>` — programmatic pure `.mz` assertions (e.g., `check disjoint(a, b)`).
  - `monophonic(0.03125beats)` — overlap check on performed tones of monophonic lines (measured in performed seconds).
  - `prosody(max_phrase = 5.5s)` — embedded CMUdict syllable/slur alignment and breath-phrase duration check on performed tones.
  - `range(G3..F5)` — pitch-range envelope check on performed tones of melodic/vocal parts.
  - `overrun` — variable-speed sample duration check against sustained notes on `sampler.zones` instruments.
  - `zone_coverage` — checks that every note on a `sampler.zones` track matches an assigned zone.
- **Acoustic (`mz check --audio`, rendered 48 kHz PCM):**
  - `lufs(min..max)` — BS.1770-4 integrated loudness (`LUFS`).
  - `lra(< max)` — loudness range (`LU`).
  - `true_peak(< -1.0dBTP)` — 4x oversampled true-peak ceiling (`dBTP`).
  - `crest(> min)` — peak-to-RMS crest factor (`dB`).
  - `ltas(low..high, min..max)` — long-term average spectrum band energy (`dB`).
  - `ms_ratio(min..max)` — mid/side energy ratio (`dB`).
  - `sub_mono_corr(< 150Hz, > 0.95)` — low-end phase correlation.
  - `stem_null(< -90dB)` — stereo residual RMS in dBFS against a 48 kHz reference WAV passed via `--reference <target>=<file.wav>`.

Every numeric rule honors its written comparator (`< x`, `> x`, or `a .. b`), and acoustic rules accept an optional `scope = full | section | any | "section" | "section#k"` argument.

Exit statuses: `0` when all checks pass (compile warnings alone do not fail), `1` when any rule or assertion fails, `2` on usage errors (including malformed, duplicate, or unreferenced `--reference` flags), `3` on compile errors, and `4` on render or runtime failures (including missing, unreadable, or non-48 kHz `--reference` WAVs).

### 2. Section Delta Comparison Table

When tuning a mix or arrangement change, compare baseline vs candidate on the exact same section (`--section <sec#k>`), never using `--preview`. To balance a few players by ear first, `mz render <piece_dir> --only gtr_l,gtr_r --section chorus#1 --preview` renders just their mix from a cold start:

```bash
# 1. Baseline render & saved acoustic metric baseline
mz render <piece_dir> --section chorus#1 -o /tmp/ab_base.wav
mz check --audio <piece_dir> --section chorus#1 --save-baseline /tmp/ab_base.json

# 2. Apply candidate edit, then render & check deltas against the saved baseline
mz render <piece_dir> --section chorus#1 -o /tmp/ab_cand.wav
mz check --audio <piece_dir> --section chorus#1 --baseline /tmp/ab_base.json
```

Summarize the delta cleanly in a compact table before deciding:

| Metric | Target | Baseline | Candidate | Delta | Status |
| --- | --- | --- | --- | --- | --- |
| Integrated LUFS | `-10.5..-8.5 LUFS` | `-9.4` | `-9.3` | `+0.1 LU` | Pass |
| True Peak | `< -1.0 dBTP` | `-1.2` | `-1.1` | `+0.1 dB` | Pass |
| Sub Mono Corr (<150 Hz) | `> 0.95` | `0.98` | `0.99` | `+0.01` | Pass |
| LTAS 2–5 kHz | `-18..-12 dB` | `-14.6` | `-13.9` | `+0.7 dB` | Pass |

### 3. Stem-Null Parity Verification (`--reference`)

Use `stem_null` whenever a change is expected to be **observationally equivalent** (for example: CST formatting, `std/` refactoring, or patch/DSP equivalence). `stem_null(< X dB)` compares the target's rendered stereo signal (track, bus, or `master`) against a 48 kHz reference WAV of the exact same frame count and reports the stereo residual RMS in dBFS.

1. Render the baseline at 48 kHz (`mz check --audio` renders at 48 kHz and has no `--sample-rate` flag):
   ```bash
   # Full-mix baseline (add --section <sec#k> for a section null check)
   mz render <piece_dir> -o /tmp/base_master.wav

   # Or export specific track and/or bus stems as 48 kHz WAV
   # (`--only` accepts track and bus IDs directly; do not combine `--only` with `--buses`)
   mz stems <piece_dir> --only gtr,band_bus --format wav -o /tmp/base_stems
   ```
   For section checks, render the baseline with the same `--section <sec#k>` so frame counts match.
2. Declare `check <target>: stem_null(< -90dB)` (or the required tolerance) in the piece. Even a residual below −120 dBFS can be nonzero. For exact equality, compare the PCM samples directly or use `cmp` on two WAVs written with identical headers.
3. Make the candidate edit.
4. Run `mz check` with `--reference <target>=<file.wav>` (repeatable, one per target; implies `--audio`):
   ```bash
   mz check --audio <piece_dir> --reference master=/tmp/base_master.wav
   mz check --audio <piece_dir> \
     --reference gtr=/tmp/base_stems/gtr.wav \
     --reference band_bus=/tmp/base_stems/bus_band_bus.wav
   ```
   - Without `--reference` for a target that declares `stem_null`, the rule reports an `Unverified` result.
   - A reference with a different frame count fails with a `Failed` result naming both frame counts.
   - Passing `--reference` for a target with no `stem_null` rule or passing the same target twice exits `2` (usage error); a missing, unreadable, or non-48 kHz reference WAV needed in the selected scope exits `4` (runtime failure).
5. **Section-vs-full equivalence:** `--section <sec#k>` renders are sample-identical to the corresponding frames of the full render (state is restored from `$XDG_CACHE_HOME/mz/checkpoints/`, or the prefix is rendered and checkpointed), so a checkpointed section render nulls against the matching frame slice of the full render.
6. **External plugins:** If an external CLAP/VST3 plugin is in the chain, note its `RenderHorizon::OpaqueCachedStem` status and pass `--fresh` on `mz render` for the full reference render. This bypasses stem reads, including native strings. Vocal phrases still come from the cache unless you also pass `--fresh-vocals`, which calls the vocal backend. Section renders can still restore checkpoints. Add `--receipt` to capture the actual cache decisions.

### 4. Blind A/B Hand-Off

When objective metrics pass on both candidates and the difference is aesthetic:
- Inside `mz desk`, the A/B/X player automatically applies BS.1770 loudness-matching gain relative to the quieter clip in the selected pair, draws X randomly from A or B per trial, and hides X's loudness until reveal.
- For standalone audition files compared outside `mz desk`, trim candidate gain so integrated loudness matches within `±0.2 LUFS` and strip identifying labels, or pass both renders to `mz-request` for blind A/B/X in `mz desk`.

## Rules

- Never accept `--preview` (`RenderHorizon::ApproximateAudition`) renders for check sign-off or stem-null claims.
- Resolve every failed rule and account for each warning and unverified result before sign-off.
- When an external vocal backend is unavailable, `--allow-vocal-fallback` renders with the built-in voice and emits a `render.vocal_fallback` `Warn` row; do not treat a fallback render as vocal sign-off.
- Clean up `/tmp` renders or keep generated audio outside git.
