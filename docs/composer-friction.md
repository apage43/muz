# Composer Friction Protocol & Live Log

Record language, type-system, standard-library, or engine friction encountered while composing or producing with `mz` here—even when a local workaround lets a piece proceed.

## What Belongs Here

- Musical idioms that `.mz` syntax, `FormSpine`, lenses, or `perform` rules make awkward, verbose, or brittle.
- Engine performance, caching, checkpointing, or diagnostic gaps encountered in real projects.
- Always describe composition shapes anonymously (for example, "a 20-track arrangement with polymetric 5/8 synth ostinato"). Never include personal piece titles, lyrics, commercial reference artists, or private workspace details.

## Choosing a Resolution

1. First check whether existing `.mz` primitives and `FormSpine` / `Gesture` data already express the musical intent cleanly.
2. When a primitive is genuinely missing, add the smallest orthogonal capability in the core (`S`, `P`, or `G`) and put musical policies or instrument recipes in `std/` or `packs/`.
3. Remove each resolved entry in the commit that fixes it alongside focused synthetic tests.

---

## Active Friction Log

- **`fx.stutter` with non-zero static `tape_stop` accumulates and replays buffered audio while `active == 0.0`:** In a 38-track rock/orchestral arrangement using `fx.stutter` on a rhythm-guitar bus for a single 2-beat transition tape-stop (`active` automated to `1.0` only during the transition, `0.0` everywhere else, with static `tape_stop: 0.85` and `mix: 1.0`), `Stutter::live()` still ran at slowed playback speed (`1 - tape_stop`) while inactive—smearing transient alignment across the track and replaying ~4 seconds of buffered guitar chugs into the silent outro tail after the final dead-stop. *Workaround:* default `mix: 0.0` and `tape_stop: 0.0` on the insert and automate both parameters on/off strictly inside the target transition window alongside `active`. *Expected behavior:* when `active == 0.0`, `fx.stutter` should pass dry audio cleanly with zero tape-stop slowdown/buffer-replay bleed.

- **Acoustic checks cannot distinguish full-master and section scopes.** In a five-track arrangement with deliberately quiet sections, the full master passed its integrated loudness floor. `mz check --section` reapplied that floor to each shorter window and exited with a failure for the quiet sections, though their true peak and sub correlation passed. *Workaround:* run `mz check --audio` for the full-master verdict and read section telemetry from `--save-baseline` output separately. *Expected behavior:* support full-only and section-specific loudness constraints while allowing peak and correlation rules to apply to both scopes.

- **A block-form part with no `in <section>` is silently limited to the first section.** `part x : Poly { score { #{full_song_pattern} } }` compiled and rendered only the first section of an 88-bar piece with no diagnostic; `part x : Poly = pattern` covers the whole timeline. *Expected behavior:* cover the whole form, or warn that notes were dropped.

- **`lyrics` accepts only a string literal.** Five vocal parts sharing one chorus text had to repeat it inline, although `score` can splice a shared `let` pattern. *Expected behavior:* `lyrics` accepts a string expression.

- **The bundled vocal worker ignores piece-local `voices`.** A piece-local `vocals.json` selected the backend, but synthesis failed to find the voices declared in the same file until an environment variable pointed the worker at it. *Expected behavior:* pass the resolved config path or voice profile to the worker.
