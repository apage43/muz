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

- **Module-qualified sidechain keys (`E0302`):** Passing a module-qualified track reference into `mix.duck(key = mod.track_name)` fails with `E0302` even when the module is imported (`use "./drums.mz" as d`), whereas passing the bare track identifier (`key = track_name`) resolves via the global track registry. Supporting module-qualified track references (or documenting/diagnosing the global-name lookup explicitly) would make multi-file sidechain wiring more predictable.
- **`max(note.vel, c)` inside `patch : Instrument` silently zeros output:** Using `max(note.vel, 0.02)` (scalar `max` on a signal/voice expression) inside a `patch : Instrument` block compiles without diagnostic error but produces all-zero audio, whereas using `note.vel` directly renders normally. Either support `min`/`max` over voice-rate expressions cleanly or emit a clear compile-time type/signal diagnostic.
- **Correlated `noise.white()` nodes within a single `patch` voice:** Declaring two separate `noise.white()` nodes in one `patch : Instrument` (e.g., `node nl = noise.white(); node nr = noise.white()` for stereo percussion/claps/hi-hats) produces nearly identical/correlated noise streams (`LR_corr ≈ +0.995`), requiring manual allpass/filter/delay decorrelation for stereo width. Auto-salting PRNG state per lexical node ID (or accepting an optional `seed` parameter on `noise.white()`) would make stereo noise synthesis natural and predictable.
- **Nested stateful operators inside `patch` expressions (`E0210`):** Composing two stateful DSP operators in one expression (such as `filter.svf_lp(filter.svf_hp(sig, 135Hz), cut)` or passing `noise.white()` inline into `filter.svf_bp(...)`) fails with `E0210`, forcing verbose intermediate `node` bindings for every chained filter or noise source. Lowering nested stateful calls automatically to synthetic lexical nodes inside `patch` blocks would make multi-stage filter chains and percussion patches much cleaner to author.
- **`mz check` static prosody gate silently skips track-named checks (`evaluate_static_gates`):** Static prosody checks are keyed strictly by `part_id` rather than resolving `track` identifiers, so writing `check <track_name>: prosody(...)` (matching existing examples) silently returns `[]` and exits 0 instead of running the gate or emitting a diagnostic. Resolving track names to their bound part (or warning on unresolved check targets) would prevent false-green prosody passes.
- **`split_syllable_phones` strips CMUdict vowel stress digits:** `muz-score/src/lyrics.rs` (`split_syllable_phones`) emits bare unstressed vowel strings (e.g., `OW`, `AH`) rather than CMUdict stress-tagged phones (`OW1`, `AH0`), causing `prosody.stress_meter` to report `Info` (`compared_stress=false`) on `lyrics "..."` vocal parts rather than enforcing stress-vs-meter alignment.
- **`std/strings.mz::solo_cello` renders all-zero audio:** `solo_cello` (under both `MonoLegato` and `Poly`, even with `max(f, 60Hz)` removed) currently outputs `0.0` from its `bow_junction` + `delay.read`/`delay.write` waveguide loop, forcing a fallback to sampled strings.
- **`std/strings.mz::cello_body()` (`plate_body_ir` convolution) unnormalized gain:** Passing a `-10 dBFS` signal through `cello_body()` (`plate_body_ir`) outputs `+54.86 dBFS` due to unnormalized convolution IR gain. Normalizing `plate_body_ir` (e.g., unity RMS/peak calibration) would make acoustic body IRs drop-in usable without extreme gain staging surprises.
- **`scripts/mz_vocal_worker.py` Protocol v2 fails with `missing prompt wav 'None'`:** `muz-cli` (`build_vocal_synth_request`) leaves `prompt_wav: None` so `vocal_runner/phrases.rs` omits `"prompt"` in Protocol v2 (`"phrases" in req`), while `_run_soulx_locked()` only calls `resolve_voice_prompt()` in the non-batched `adapt_muz2_request()` path. As a result, `mz vocals` fails immediately with `missing prompt wav 'None'` and `mz render` silently falls back to the built-in formant synth. Resolving `p["track"]` via `resolve_voice_prompt()` inside `_run_soulx_locked()` (and reading both `voices.json` and `vocals.json` config layouts) fixes batched Protocol v2 execution.
- **`build_vocal_synth_request` ignores `Vocal(...)` / `with vibrato(...)` / `synth_opts(...)` parameters and collapses per-section `voice` IDs:** `crates/muz-cli/src/main.rs` (`build_vocal_synth_request`) hardcodes `prompt_wav: None`, `control_mode: None`, `cfg: None`, `steps: None`, `seed: None`, `scoop_cents: 0.0`, `fall_cents: 0.0`, and fixed vibrato `(5.4Hz, 28c, 0.20s)` rather than forwarding part/device options. Additionally, `part_voice_modes` is keyed solely by `part_id`, so changing `Vocal(voice = ...)` across sections of the same part name silently collapses to one voice unless authored as separate parts.
- **Silent fallback to built-in formant synth when `$MZ_VOCAL_BACKEND` is unset:** `VocalBackend::from_env()` only reads `$MZ_VOCAL_BACKEND` and ignores `$XDG_CONFIG_HOME/mz/vocals.json`, silently falling back to `vocal_formant.rs` (which cannot articulate intelligible English lyrics) with no warning during `mz render`.
- **`mz_vocal_worker.py` 8 GB GPU VRAM fragmentation & score-mode pitch/tail polish:** Retaining multiple encoded prompt tensors on CUDA without `torch.cuda.empty_cache()` between phrases triggers `CUBLAS_STATUS_EXECUTION_FAILED` on 8 GB GPUs. Additionally, `control="score"` with frame-aligned studio prompt `.meta.json` produces far more natural consonants and human phrasing than synthetic-F0 `control="melody"`, and benefits from built-in optional Praat PSOLA pitch-centering, outlier-seed auto-retry, and soft trailing `<SP>` tail fades.

*(Recent language-ergonomics upgrades resolved:)*

- **Resolved:** Per-pad `fx:`, `sends:`, arbitrary instrument/zone `source:`, deterministic cross-pad `choke_group` truncation, and `<track>.<pad>` sidechain/automation taps on `kit(...)` via compile-time lowering (with automatic fast-path retention for simple kits).
- **Resolved:** Read-only `FormSpine` reflection (`section()`, `sections()`, `at()`, `harmony()`) plus declarative `mute [targets...] during ...` blackout windows and `std/automation.mz` (`window`, `blackout`) / `std/mix.mz` (`mix.duck(key = ...)`, `mix.dyn_eq(key = ...)`).
- **Resolved:** Tempo-synced `beats` units on `fx.delay` (`time`/`time_s`) and `fx.stutter` (`slice`/`slice_s`), plus `lfo.sync(...)` and `sin`/`cos` inside `patch` blocks.
