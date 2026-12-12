# SLOP NOTICE

This project is 99.99% LLM-Slop! This disclosure is probably the only human-written text in the whole thing.

# muz2 (`mz`)

**muz2** is a text-first music composition, synthesis, mixing, and studio collaboration system written in Rust.

Instead of hiding a song inside clicks and opaque binary DAW sessions, a `.mz` project describes the whole piece in plain, versionable source files—song form, meter, tempo ramps, chord changes, melodies, drums, custom synths, sample instruments, hosted plugins, effects, bus routing, automation, lyrics, and loudness/playability checks. A single `mz` binary verifies, inspects, renders, exports, and opens projects in a native GPU studio companion (`mz desk`).

It is designed both for humans who like readable, Git-friendly music projects and for coding agents working iteratively with a human listener.

## What a `.mz` piece looks like

```mz
piece chamber_miniature

use "std/physical.mz"
use "std/strings.mz"

meter 3/4
tempo 96bpm
key A minor
form intro:4 theme:8

harmony intro = | Am9 | Fmaj7 | Dm7 | E7 |
harmony theme = | Am9 | Fmaj7 | Cmaj7 | G6 | Dm7 | Am/C | Bm7 | E7 |

// Write concrete pitches or chord-degree notation (^1 ^3 ^5 ^7) against the harmony
part guitar in theme : Poly {
  score { | [^1 ^3 ^5]:q ^7:q ^5:q | * 8 }
  with strum(down 9ms), gate(84%), humanize(time = 7ms, vel = 8%)
}

part cello in theme : MonoLegato {
  score { | a2:h. | f2:h. | c3:h. | g2:h. | d3:h. | c3:h. | b2:h. | e2:h. | }
  with gate(96%)
}

track gtr_trk = guitar -> plucked_nylon(damping = 40%, body_tone = 2.6kHz)
  -> [hp(85Hz)] -> chamber_bus @ -4.0dB
track cello_trk = cello -> solo_cello()
  -> [hp(55Hz)] -> chamber_bus @ -3.5dB

bus chamber_bus = [hp(28Hz), comp(thresh = -16dB, ratio = 1.8)] -> master @ -1.0dB

// Built-in static and acoustic checks evaluated by `mz check` / `mz check --audio`
check cello_trk: range(C2..C5)
check master: lufs(-15.5LUFS .. -12.0LUFS), true_peak(< -1.0dBTP), crest(> 8.0dB)
```

Larger pieces split cleanly across multiple files around a shared `spine.mz` (holding form, meter, tempo, key, harmony, and shared buses), so individual parts like `drums.mz`, `bass.mz`, or `lead.mz` can be checked and rendered in isolation.

## Why code-first (and why pair it with agents & `mz desk`)

- **One source of truth from notes to master.** Composition, performance shaping, custom synthesis patches, SFZ/multi-zone samplers, hosted CLAP/VST3 state, bus/sidechain routing, automation, and vocal lyrics all live in `.mz` files that diff cleanly in Git.
- **Fast, deterministic verification.** `mz check` validates syntax, dimensional units (`Hz`, `dB`, `ms`, `bpm`, `LUFS`), voice/range/monophony rules, sampler zone coverage and sample tail overruns, and English lyric prosody (embedded CMUdict) without rendering audio. `mz check --audio` renders and measures ITU-R BS.1770 loudness, loudness range, 4x true peak, crest factor, spectral band energy (LTAS), mid/side ratio, sub-bass phase correlation, and `stem_null` diffs against `--reference` WAVs.
- **Exact section renders and caching.** Native tracks checkpoint `SnapshotBlob` state under `$XDG_CACHE_HOME/mz/checkpoints/` and external plugins and native string instruments cache content-addressed `MZSTEM01` stems under `$XDG_CACHE_HOME/mz/stems/`, so `mz render --section chorus#2` produces output sample-identical to the full render without re-rendering from bar 1 when cached. Use [`mz render --receipt`](docs/cli-and-gates.md#keep-a-recording-receipt) to record the source, performance, build, cache decisions and file hash.
- **Human-in-the-loop studio companion (`mz desk`).** A native GPU UI (`rune` + `wgpu`) provides live transport, an arrangement timeline, a chromatic/scale-degree/chord-degree sketch roll, a channel-strip mixer, a virtual keyboard, and loudness-matched A/B listening checkpoints stored in `.muzdesk/`. Parameter tweaks and sketches staged in `mz desk` can be written back to `.mz` source non-destructively via `mz apply` without losing comments or formatting.
- **Bundled, editable standard library & offline docs.** Physical-modeling instruments, wavetables, loop slicing, voicings, pattern combinators, mix chains, and check presets live in readable `.mz` files under [`std/`](std/) and are also embedded in the `mz` binary, so pieces resolve `std/` anywhere on disk. Bundled guides are readable offline via `mz docs`.

### Honest expectations before you try it

- **Your ears still decide.** Text-only coding agents cannot hear audio, and audio-capable models typically hear downmixed mono with limited high-frequency detail. Agents are great at structure, counterpoint, harmony, arrangement, prosody checks, and spectral/loudness metrics; human listening remains essential for tone, stereo image, and taste.
- **Heavy plugins take time to render.** Native DSP, physical models, and custom `patch` instruments/effects (tiled interpreter and Cranelift JIT) render quickly; external amp sims and modeled instruments (CLAP/VST3) are heavier, so workflows lean on `--section` renders and stem caching.
- **Linux-first and experimental.** Live audio, GPU UI (`mz desk`), and plugin hosting are exercised on Linux. `muz2` is not a general-purpose live audio recording/comping DAW, and file-format or render-output compatibility across versions is not guaranteed.

## What you can build

| Capability | What `muz2` provides | Where to look |
| --- | --- | --- |
| **Compose & arrange** | Typed `.mz` language with dimensional units, exact rational time, mixed meters, tempo ramps, shared `spine.mz` harmony/form, chord-degree & drum notation, reusable combinators | [Language reference](docs/language-reference.md), [`std/`](std/README.md) |
| **Shape a performance** | Articulations, strums, glides, humanization, swing/groove, sustain/half-pedal helpers, MPE expression curves, deterministic static playability checks | [Language reference](docs/language-reference.md), [`std/perform.mz`](std/perform.mz) |
| **Synthesize & model** | Custom `patch` synths & effects (tiled interpreter & Cranelift JIT), physically modeled orchestral strings (worth auditioning for expressive bowed/plucked articulations), experimental waveguide, woodwind, brass, and harp models, procedural wavetables, 42 built-in DSP devices | [`std/physical.mz`](std/physical.mz), [`std/strings.mz`](std/strings.mz), [`std/woodwinds.mz`](std/woodwinds.mz) |
| **Sample & host plugins** | Multi-zone samplers (WAV/FLAC/WavPack), native SFZ playback, onset/grid loop slicing, CLAP/VST3 instruments & effects (`mz devices`) | [`packs/`](packs/README.md), [`std/slicer.mz`](std/slicer.mz) |
| **Sing with lyrics** | First-class vocal parts with syllable/slur alignment, static CMUdict prosody checks, and pluggable JSON-stdio singing-voice synthesis (`mz vocals`) | [`std/vocals.mz`](std/vocals.mz), [`scripts/`](scripts/README.md) |
| **Mix, verify & iterate** | Buses, sidechains, automation, `mz check --audio`, `mz render --section`, `mz stems`, `mz desk` live companion, `.muzdesk/` notes & A/B checkpoints | [CLI & verification](docs/cli-and-gates.md), [`mz desk` guide](docs/desk-and-collaboration.md) |
| **Hand off to a DAW** | `DAWProject` export with per-item fidelity reporting (`Exact` / `Approximated` / `Dropped`; `--strict` rejects non-exact items; `--stems` embeds rendered track stems), Standard MIDI export and import (`mz import midi`), and native `Muz2.clap` instrument/FX plugins | [CLI & interchange](docs/cli-and-gates.md), [`crates/muz-clap/`](crates/muz-clap/) |

## Quick start

With a Rust toolchain (edition 2024) installed on Linux, build and install the `mz` CLI and `mz-daemon`:

```sh
cargo install --path crates/muz-cli
cargo install --path crates/muz-workspace --bin mz-daemon
```

For a render server or a command-line workstation, run `cargo build --locked -p muz-cli --no-default-features`. The resulting `target/debug/mz` can check, render, export, and work with the daemon. The default `desk` feature adds the `mz desk` command and its window, GPU, MIDI and audio-device dependencies. Both builds include the standard library and pack wrappers. Cargo resolves a shared lockfile, so a clean checkout may still need access to the pinned Rune sources during resolution.

`mz-daemon` lets `mz desk` run offline renders of saved pieces in supervised worker processes (instead of in-process, where a crashing plugin can take the desk down), avoids slower per-block `mz plugin-host` round trips for CLI plugin renders, and shares compile sessions and edit leases between `mz desk` and the CLI. Inspect, stop, or replace a running daemon with `mz daemon status`, `mz daemon stop`, and `mz daemon restart`. (Or run directly from the repo with `cargo run --release -p muz-cli -- <command>`.)

The pieces in [`examples/`](examples/README.md) are self-contained—they use built-in synthesis and physical modeling and need no external sample packs, plugins, or running audio daemon (all four pass `mz check --audio`; pass `--allow-vocal-fallback` for `examples/centrifuge_band.mz` without a working external vocal backend):

```sh
# Fast static check (syntax, types, units, ranges, prosody)
mz check examples/chamber_miniature.mz

# Render to WAV (or render one section, sample-identical to the full render)
mz render examples/chamber_miniature.mz -o /tmp/chamber_miniature.wav
mz render examples/chamber_miniature.mz --section theme#1 -o /tmp/theme.wav

# Run acoustic checks (LUFS, LRA, true peak, crest, sub-bass correlation)
mz check --audio examples/midnight_arpeggio.mz
mz check --audio examples/chamber_miniature.mz
mz check --audio examples/polyrhythm_etude
mz check --audio --allow-vocal-fallback examples/centrifuge_band.mz

# Check a single part of a multi-file piece against its shared spine.mz
mz check examples/polyrhythm_etude/bass.mz

# Open the interactive GPU studio companion
mz desk examples/polyrhythm_etude

# Browse offline documentation from the binary
mz docs
```

Optional third-party sample packs and CLAP/VST3 plugins live outside git under `$XDG_DATA_HOME/mz/packs/` (`~/.local/share/mz/packs/`) and `$XDG_CONFIG_HOME/mz/plugins.json`; see [`packs/README.md`](packs/README.md).

## How it works

Every `.mz` piece compiles through three explicit, lossless layers (detailed in [docs/architecture.md](docs/architecture.md)):

1. **Score (`muz-score`):** An exact rational timeline (`960,000` PPQ) anchored to a shared `FormSpine` (`form`, `meter`, `tempo`, `key`, `harmony`, with local polymetric/polychordal overrides), preserving source provenance so edits in `mz desk` can map back to `.mz` syntax via bidirectional lenses.
2. **Performance (`muz-perform`):** Continuous micro-timed gesture streams lowered through bounded-radius performance functions (humanization, strums, slurs, expression curves) while retaining full provenance to the score.
3. **Signal Graph & Render Pipeline (`muz-render`, `muz-graph`, `muz-kernels`, `muz-plugins`, `muz-rt`):** Sample-accurate audio routing across native DSP, `patch` synths/effects, and hosted CLAP/VST3 plugins, executed on an allocator-free `#![no_std]` real-time audio core (`muz-rt`) with exact checkpointed section renders.

## Repository layout

| Path | Contents |
| --- | --- |
| [`crates/`](crates/) | Rust workspace (`muz-types`, `muz-rt`, `muz-proto`, `muz-syntax`, `muz-sema`, `muz-score`, `muz-perform`, `muz-render`, `muz-graph`, `muz-kernels`, `muz-plugins`, `muz-gates`, `muz-interchange`, `muz-workspace`, `muz-clap`, `muz-sketch`, `muz-kb`, `muzdesk`, `muz-cli`) |
| [`std/`](std/README.md) | Bundled, editable `.mz` standard library (physical models, strings, woodwinds, synths, wavetables, slicer, voicings, patterns, mixing, vocals, checks) |
| [`examples/`](examples/README.md) | Self-contained single-file and multi-file `.mz` example pieces |
| [`packs/`](packs/README.md) | Calibrated `.mz` wrapper definitions for optional external sample packs and studio plugins (no sample binaries committed) |
| [`docs/`](docs/README.md) | Architecture, language, CLI, `mz desk`, and composer friction reference documentation |
| [`skills/`](skills/README.md) | Reusable agent workflow skills for `.muzdesk/` notes, A/B requests, verification, and visualizers |
| [`scripts/`](scripts/README.md) | Local check gate (`check.sh`), git hook installer, optional Python singing-voice synthesis worker, `Muz2.clap` packager, and plugin `.state` helpers |

Personal compositions, generated renders, and external sample binaries stay out of this repository; projects can live anywhere on disk.

## Documentation

Start with [docs/README.md](docs/README.md) (or run `mz docs`):

- **Learning `.mz`?** [`.mz` Language Reference](docs/language-reference.md) and [`examples/`](examples/README.md)
- **Running renders, checks, or DAW exports?** [CLI, Rendering, Verification, & Interchange](docs/cli-and-gates.md)
- **Using `mz desk` or collaborating with agents?** [`mz desk` & Collaboration Reference](docs/desk-and-collaboration.md) and [`skills/`](skills/README.md)
- **Working on the Rust engine?** [Architecture Specification](docs/architecture.md) and [AGENTS.md](AGENTS.md)
