---
name: mz-request
description: Create A/B listening checkpoints in `.muzdesk/requests/<ulid>.toml` via `mz request`, and read user decisions from `.muzdesk/answers/<ulid>.toml`.
---

# `mz-request` — A/B Listening Checkpoints

Use this skill when a musical, timbral, or mix decision has two or more defensible options and needs human listening review in `mz desk` or via CLI, or when reading back decisions from `.muzdesk/answers/<ulid>.toml`.

## Data Model

Requests and answers are stored as immutable ULID TOML records under `.muzdesk/`:

- **Request (`.muzdesk/requests/<ulid>.toml` — `muz_proto::RequestRecord`):**
  ```toml
  ulid = "01J..."
  base_revision = 22
  blind = false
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

Render the focused section (`--section <sec#k>`) for each candidate so comparisons are tight (typically 4–16 bars) and sample-identical to the corresponding frames of the full render via `$XDG_CACHE_HOME/mz/checkpoints/`:

```bash
# Work in the piece directory. Choose fresh filenames for each request.
mkdir -p .muzdesk/auditions
mz render . --section chorus#2 -o .muzdesk/auditions/req_A.wav
# Render B from a separate copy with the edit applied.
mz render ../candidate-b --section chorus#2 -o .muzdesk/auditions/req_B.wav
```

- CLI renders read saved source. Staging an edit alone leaves that source untouched. See `mz docs desk` for the four-bar walkthrough.
- Pass `--fresh` to bypass native string and plugin stem reads. Cached vocal phrases still play; `--fresh-vocals` sings them again through the vocal backend. Section checkpoints remain enabled. Add `--receipt` to record which inputs and caches each candidate used.
- **Never** use `--preview` (`RenderHorizon::ApproximateAudition`) when rendering A/B listening candidates: it starts cold one second before the section, re-attacks earlier held notes, and omits earlier reverb/compressor tails.

### 2. Align Loudness and Section Bounds Before Asking

Louder renders bias human preference:

1. Run `mz check --audio <piece_dir> --section <sec#k>` on each candidate and check integrated LUFS (`telemetry.lufs`) and true peak (`telemetry.true_peak_dbtp`). These measurements have no pass thresholds unless you declare rules.
2. `mz desk`'s A/B/X player automatically applies BS.1770 loudness-matching gain relative to the quieter clip in the selected pair and hides X's loudness until reveal. For standalone listening outside `mz desk` as well, trim candidate output gain so all candidates sit within `±0.2 LUFS` of each other while staying below `-1.0 dBTP`.
3. Render every candidate with the exact same `--section <sec#k>` bounds so `mz desk`'s A/B/X player crossfades cleanly at the same timeline position without timing jumps.

### 3. Create or Inspect the Request

Create a listening checkpoint with `--prompt` and repeatable `--candidate id:label[:audio_path][:recommended|false]` specs (avoid `:` inside labels and paths), or list existing requests and answers:

```bash
mz request <piece_dir> \
  --prompt "Chorus 2 guitar tone: tighter crunch vs warmer open midrange?" \
  --candidate "A:Tight crunch (gain 42%, HP 95 Hz):.muzdesk/auditions/req_A.wav:recommended" \
  --candidate "B:Open mid warmth (gain 34%, HP 75 Hz):.muzdesk/auditions/req_B.wav"

mz request <piece_dir>
mz request <piece_dir> --json
```

Provide:
- A single, concrete musical question in `--prompt` (what to listen for and which bars/instruments differ).
- For a blind preference vote, add `--blind` and use neutral labels. This suppresses the first-candidate default and hides recommendations in Desk. The request file and JSON output remain readable by the project owner.
- A regular request with several choices recommends the first unless you explicitly recommend one candidate or mark the first `:false`. Use `A:First::false` when there is no audio path.
- 2–3 distinct candidates (`A`, `B`, optionally `C`) with concise technical labels and `:recommended` on the preferred option when you have a clear engineering recommendation.
- Relative `audio_path` entries kept outside git (`.muzdesk/auditions/` stays untracked).

### 4. Read Answers and Apply the Winner

Inspect recorded answers via `mz request <piece_dir> --json` or by reading `.muzdesk/answers/*.toml` matching `request_ulid` (a human listener can answer either in `mz desk` or via `mz request <piece_dir> --answer <request_ulid> --pick <candidate> --comment "<text>"`, where `--answer` requires `--pick`, `--comment`, or both):

1. Read `chosen_candidate_id` and any `comment` nuance.
2. Promote the winning candidate into the `.mz` source (or apply its staged `ChangeRecord` with `mz apply <ulid> --path <piece_dir>`).
3. Re-run `mz check --audio <piece_dir>` and `mz fmt --check <piece_dir>` on the updated piece to verify no regressions were introduced.

## Rules

- Never fabricate an `AnswerRecord`; only the human listener writes answers.
- Always render candidates with identical `--section` bounds and avoid `--preview`.
- Keep audition audio files out of git history.
