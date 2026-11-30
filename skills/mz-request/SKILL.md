---
name: mz-request
description: Create loudness-matched A/B listening checkpoints in `.muzdesk/requests/<ulid>.toml` via `mz request`, and read user decisions from `.muzdesk/answers/<ulid>.toml`.
---

# `mz-request` — Loudness-Matched A/B Listening Checkpoints

Use this skill when a musical, timbral, or mix decision has two or more defensible options and needs human listening review in `mz desk` or via CLI, or when reading back decisions from `.muzdesk/answers/<ulid>.toml`.

## Data Model

Requests and answers are stored as immutable ULID TOML records under `.muzdesk/`:

- **Request (`.muzdesk/requests/<ulid>.toml` — `muz_proto::RequestRecord`):**
  ```toml
  ulid = "01J..."
  base_revision = 22
  prompt = "Chorus 2 guitar tone: tighter crunch vs warmer open midrange?"

  [[candidates]]
  id = "A"
  label = "Tight crunch (gain 42%, HP 95 Hz)"
  audio_path = ".muzdesk/auditions/01J_A.wav"
  recommended = true

  [[candidates]]
  id = "B"
  label = "Open mid warmth (gain 34%, HP 75 Hz)"
  audio_path = ".muzdesk/auditions/01J_B.wav"
  recommended = false
  ```

- **Answer (`.muzdesk/answers/<ulid>.toml` — `muz_proto::AnswerRecord`):**
  ```toml
  ulid = "01J..."
  request_ulid = "01J..."
  chosen_candidate_id = "B"
  comment = "B leaves more room for the snare and vocal chest resonance."
  ```

## Workflow

### 1. Render Candidate Sections Deterministically

Render only the focused section (`--section <sec#k>`) for each candidate so comparisons are tight (typically 4–16 bars) and fast via `RenderHorizon` checkpoints/LRU stem caches:

```bash
mz render <piece_dir> --section chorus#2 -o .muzdesk/auditions/<req>_A.wav
# switch or stage candidate B, then:
mz render <piece_dir> --section chorus#2 -o .muzdesk/auditions/<req>_B.wav
```

- Pass `--fresh` if an external CLAP/VST3 plugin state changed outside the cache key and you want to bypass `$XDG_CACHE_HOME/mz/stems/`.
- **Never** use `--preview` (`ApproximateAudition`) when rendering A/B listening candidates; pre-roll approximations can distort reverb tails and compressor release envelopes.

### 2. Loudness-Match Every Candidate Before Asking

Louder renders bias human preference. Before publishing a request:

1. Run `mz check --audio <piece_dir> --section <sec#k>` on each candidate and check integrated LUFS (`lufs`) and true peak (`true_peak`).
2. Trim candidate output gain so all candidates sit within `±0.2 LUFS` of each other while staying below `-1.0 dBTP`.
3. Confirm identical start/end `ScoreTick` bounds so `mz desk`'s A/B/X switcher can toggle seamlessly mid-playback without phase or timing jumps.

### 3. Create the Request

Create or inspect listening checkpoints via `mz request`:

```bash
mz request <piece_dir>
```

Provide:
- A single, concrete musical question in `prompt` (what to listen for and which bars/instruments differ).
- 2–3 distinct candidates (`A`, `B`, optionally `C`) with concise technical labels and one `recommended = true` candidate when you have a clear engineering preference.
- Relative `audio_path` entries kept outside git (`.muzdesk/auditions/` is ignored by VCS).

### 4. Read Answers and Apply the Winner

Inspect `.muzdesk/answers/*.toml` matching `request_ulid`:

1. Read `chosen_candidate_id` and any `comment` nuance.
2. Promote the winning candidate into the `.mz` source (or apply its staged `ChangeRecord` with `mz apply <ulid>`).
3. Re-run `mz check --audio` and `mz fmt --check` on the updated piece to verify no regressions were introduced.

## Rules

- Never fabricate an `AnswerRecord`; only the human listener writes answers.
- Always loudness-match candidates (`±0.2 LUFS`) and align exact section lengths.
- Keep audition audio files out of git history.
