---
name: mz-ab
description: Run deterministic stem-null checks, section LUFS/LTAS/true-peak delta tables, and blind A/B verification using `mz check --audio`, `mz render --section`, and `mz stems`.
---

# `mz-ab` — Stem-Null, Delta Tables, and Blind A/B Verification

Use this skill to verify that refactors, synthesis swaps, mix adjustments, or interchange exports preserve musical integrity and hit quantitative targets without regressions.

## Verification Modes

### 1. Quantitative Verification (`mz check` / `mz check --audio`)

Run all static `check` rules (`< 10 ms`) or both static and rendered acoustic `check` rules (optionally scoped to one section):

```bash
mz check <piece_or_dir>
mz check --audio <piece_or_dir>
mz check --audio <piece_or_dir> --section chorus#2
```

Core metrics emitted as typed `muz_types::CheckMetric` (`GateMetric`) records:
- **Static (`mz check`, `< 10 ms`):**
  - `check <bool_expr>` — programmatic pure `.mz` assertions (e.g., `check disjoint(a, b)`).
  - `monophonic(1/32beats)` — overlap check on monophonic lines.
  - `prosody(max_phrase = 5.5s)` — embedded CMUdict syllable/slur alignment and breath-phrase duration check.
  - `range(G3..F5)` — pitch-range envelope check on melodic/vocal parts.
  - `overrun` — variable-speed sample duration integral check against sustained notes.
- **Acoustic (`mz check --audio`, rendered PCM):**
  - `lufs(min..max)` — BS.1770-4 integrated loudness (`LUFS`).
  - `lra(< max)` — loudness range (`LU`).
  - `true_peak(< -1.0dBTP)` — 4x oversampled true-peak ceiling (`dBTP`).
  - `crest(> min)` — peak-to-RMS crest factor (`dB`).
  - `ltas(low..high, min..max)` — long-term average spectrum band energy (`dB`).
  - `ms_ratio(min..max)` — mid/side energy ratio (`dB`).
  - `sub_mono_corr(< 150Hz, > 0.95)` — low-end phase correlation.
  - `stem_null(< -80dB)` — bit/residual null depth against a baseline stem or mix.

### 2. Section Delta Comparison Table

When tuning a mix or arrangement change, compare baseline vs candidate on the exact same section (`--section <sec#k>`), never using `--preview`:

```bash
# 1. Baseline render & acoustic checks
mz render <piece_dir> --section chorus#1 -o /tmp/ab_base.wav
mz check --audio <piece_dir> --section chorus#1

# 2. Apply candidate edit, then render & check again
mz render <piece_dir> --section chorus#1 -o /tmp/ab_cand.wav
mz check --audio <piece_dir> --section chorus#1
```

Summarize the delta cleanly in a compact table before deciding:

| Metric | Target | Baseline | Candidate | Delta | Status |
| --- | --- | --- | --- | --- | --- |
| Integrated LUFS | `-10.5..-8.5 LUFS` | `-9.4` | `-9.3` | `+0.1 LU` | Pass |
| True Peak | `< -1.0 dBTP` | `-1.2` | `-1.1` | `+0.1 dB` | Pass |
| Sub Mono Corr (<150 Hz) | `> 0.95` | `0.98` | `0.99` | `+0.01` | Pass |
| LTAS 2–5 kHz | `-18..-12 dB` | `-14.6` | `-13.9` | `+0.7 dB` | Pass |

### 3. Stem-Null Parity Verification

Use stem-null testing whenever a change is expected to be **observationally equivalent** (for example: CST formatting, `std/` refactoring, `SnapshotBlob` checkpoint seek vs full-pass render, `patch_jit` vs interpreter, or `Muz2.clap` / `DAWProject` roundtrip):

1. Export stems or full mixes for both paths:
   ```bash
   mz stems <piece_dir>
   mz render <piece_dir> --fresh -o /tmp/full_fresh.wav
   mz render <piece_dir> --section chorus#2 -o /tmp/sec_checkpoint.wav
   ```
2. Verify residual RMS/peak difference meets the `stem_null` check threshold (typically `< -90 dB` for float DSP parity or `< -120 dB` for bit-exact checkpoint restores).
3. If an external CLAP/VST3 plugin is in the chain, note its `RenderHorizon::OpaqueCachedStem` status and pass `--fresh` when confirming uncached determinism.

### 4. Blind A/B Hand-Off

When objective metrics pass on both candidates and the difference is aesthetic:
- Match integrated loudness to within `±0.2 LUFS`.
- Strip identifying filenames in the audition deck or pass both renders to `mz-request` so the listener can toggle blind A/B/X inside `mz desk`.

## Rules

- Never accept `--preview` (`ApproximateAudition`) renders for check sign-off or stem-null claims.
- Never report a pass if any `CheckSeverity::Fail` (`GateSeverity::Fail`) metric remains unresolved.
- Clean up `/tmp` renders or keep generated audio outside git.
