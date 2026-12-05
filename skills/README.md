# Agent Skills (`skills/`)

Reusable skills for `mz` studio workflows:

- [`mz-note`](mz-note/SKILL.md) — Read, triage, and resolve `.muzdesk/notes/<ulid>.toml` entries via `mz note`, `mz changes`, and CAS-guarded `mz apply`.
- [`mz-request`](mz-request/SKILL.md) — Create A/B listening checkpoints in `.muzdesk/requests/<ulid>.toml` via `mz request` and consume `.muzdesk/answers/<ulid>.toml`.
- [`mz-ab`](mz-ab/SKILL.md) — Run deterministic stem-null checks (`--reference`), section LUFS/LTAS/true-peak delta tables, and blind A/B verification with `mz check --audio`, `mz render --section`, and `mz stems`.
- [`mz-visualizer`](mz-visualizer/SKILL.md) — Build title-free, branding-free performance visualizers driven by `FormSpine` structure (`mz eval --json`) and per-track/bus audio stems (`mz stems --buses`).
