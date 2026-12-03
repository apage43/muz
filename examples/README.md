# Standalone `.mz` Examples (`examples/`)

Self-contained public `.mz` examples exercising `FormSpine`, modal `score`/`drums`/`harmony` blocks, lexical-`node` `patch` instruments, scoped `override`s, automation, sidechain routing, and deterministic `check` declarations (`mz check` / `mz check --audio`):

- [`polyrhythm_etude/`](polyrhythm_etude/) (`spine.mz`, `drums.mz`, `bass.mz`, `lead.mz`) — Multi-file spine-first composition in `D dorian` with a `7/8` bridge, `5/8` polymetric ostinato (`LocalTonalScope`), tempo ramp outro, and isolated single-part compilation (`mz check examples/polyrhythm_etude/bass.mz`).
- [`centrifuge_band.mz`](centrifuge_band.mz) — Full-band + vocal arrangement exercising chord-degree strums, multi-string glides (`~>`), vocal slurs & lyrics, sidechained `band_bus`, automation, and prosody/loudness checks.
- [`chamber_miniature.mz`](chamber_miniature.mz) — Acoustic-style chamber piece (`3/4` + `5/4` bridge) built purely from `std/physical.mz`, `std/woodwinds.mz`, and `std/strings.mz` with zero external samples. Its orchestral physical models are **experimental**; use sampled orchestral instruments in real pieces.
- [`midnight_arpeggio.mz`](midnight_arpeggio.mz) — Electronic synth groove showcasing multiple lexical-`node` synth patches, step drums, sidechain bus ducking, filter cutoff automation, and mastering checks.
