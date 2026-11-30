# Agent Skills (`skills/`)

Reusable skills for `mz` studio workflows:

- [`mz-note`](mz-note/SKILL.md) — Read, triage, and resolve `.muzdesk/notes/<ulid>.toml` entries via `mz note` and CAS-guarded `mz apply`.
- [`mz-request`](mz-request/SKILL.md) — Create loudness-matched A/B listening checkpoints in `.muzdesk/requests/<ulid>.toml` and consume `.muzdesk/answers/<ulid>.toml`.
- [`mz-ab`](mz-ab/SKILL.md) — Run deterministic stem-null checks, section LUFS/LTAS/true-peak delta tables, and blind A/B verification with `mz check --audio` and `mz render --section`.
- [`mz-visualizer`](mz-visualizer/SKILL.md) — Build title-free, branding-free performance visualizers driven by `FormSpine` structure and per-track audio stems.
