# `.mz` Language Reference

`.mz` is a statically typed, unit-checked musical score, performance, synthesis, and routing language built on a lossless concrete syntax tree (CST). Comments (`// ...`) and formatting trivia are preserved by `mz fmt` and excluded from semantic hashes (`SourceSpanTable`), so comment edits trigger zero semantic re-evaluations.

---

## 1. Module Structure & Spine-First Modularity

A piece can live in a single `.mz` file or a spine-first directory (`spine.mz` plus independent part files such as `drums.mz`, `bass.mz`, `lead.mz`).

```mz
piece polyrhythm_etude
use "std/perform.mz"
use "packs/virtuosity_drums.mz"

asset kit_sfz = "virtuosity-drums/assets/Programs/02-full-kit.sfz"
```

| Construct | Purpose |
| --- | --- |
| `piece <ident>` | Declares the piece identifier (required in `spine.mz` or single-file pieces). |
| `use "<path>"` | Imports definitions from `std/`, `packs/`, or sibling modules. |
| `asset <ident> = "<path>"` | Module-header asset binding resolved relative to the project or `$XDG_DATA_HOME/mz/packs/`. |
| `let <ident> [: <Type>] = <expr>` | Pure value binding (constants, gain targets, modifier presets). |
| `fn <ident>(<params>) [: <Type>] { ... }` | Reusable typed helper function (inferred `pure`, `asset`, or `seed` effect). |

When compiling a single part file inside a directory containing `spine.mz`, `mz check <part>.mz` and `mz render <part>.mz` load only `spine.mz`, `<part>.mz`, and their `use` imports—ignoring unrelated sibling part files even if those siblings currently contain errors.

---

## 2. Dimensional Units & Types

Numeric literals carry physical or musical dimensions and **never** coerce implicitly across dimensions:

| Dimension / Type | Literal Suffixes | Notes |
| --- | --- | --- |
| `Freq` (`Hz`) | `Hz`, `kHz` | `1.8kHz == 1800Hz` |
| `Time` (`Seconds`) | `s`, `ms` | `250ms == 0.25s` |
| `Db` | `dB`, `dBTP`, `LUFS`, `LU` | Gain, loudness, true-peak ceiling, LRA |
| `Ratio` | `%` | `65% == 0.65` |
| `Bpm` | `bpm` | Tempo and tempo ramps |
| `Semitones` | `st`, `c` | Pitch offsets and cent detune (`+4c`, `-12st`) |
| `ScoreTick` | `ticks`, `beats` | Exact rational time at `CANONICAL_PPQ = 960,000` ticks/quarter |
| Scalars & Roles | `Float`, `Int`, `Bool`, `String`, `Instrument`, `Fx` | Core expression and device types |

---

## 3. `FormSpine` Declarations

`FormSpine` establishes the piece-wide timeline, meter map, tempo map, key signature, and harmonic progression:

```mz
meter 4/4, bridge#1: 7/8
tempo 124bpm, outro#1: ramp(124bpm -> 98bpm)
key   E minor
form  intro:4 verse:8 chorus:8 bridge:4 chorus:8 outro:4

harmony verse  = | Em7 | Cmaj7 | G | D/F# | * 2
harmony chorus = | Cmaj7 | D6 | Em9 | Bm7 | * 2
```

- **Key modes (`KeyMode`):** `major`, `minor`, `dorian`, `phrygian`, `lydian`, `mixolydian`, `locrian`.
- **Occurrence indexing:** Repeated form sections are addressed as `verse#1`, `verse#2`, `chorus#2`, etc.
- **Harmony bars:** Structured `ChordSpec` symbols support triads (`C`, `Em`), `6`, `7`, `maj7`, `m7`, `m9`, `9`, `11`, `13`, `dim`, `aug`, `sus2`, `sus4`, `add9`, slash bass (`D/F#`), bar repeat multipliers (`* 2`), and `#{expr}` interpolation.

---

## 4. Parts, `score`, `drums`, `lyrics`, and `override`

### Melodic & Harmonic Parts (`score`)

```mz
part lead_vox in chorus#1 : Vocal(voice = "alto_warm", mode = Melody) {
  score {
    | r:q e5:q( g5:q f#5:e e5:e) | d5:h. r:q |
  }
  lyrics "hold lied ~ ~ ~ | home"
  with vibrato(rate = 5.4Hz, depth = 32c, delay = 220ms)
}
```

- **Voice modes:** `Poly`, `Mono`, `MonoLegato`, `PolyLegato`, `Drums`, `Vocal(voice = "...", mode = Melody|Rap|Spoken|Choir)`.
- **Pitches & degrees:** Scientific pitches (`e4`, `f#5`, `bb3`), chord degrees (`^1`, `^3`, `#^4`, `b^7`), rests (`r`), percussive mutes (`[:x]`), and simultaneous chord voicings (`[e4 g4 b4]`, `[^1 ^3 ^5 ^7]`).
- **Durations:** `:w` (whole), `:h` (half), `:q` (quarter), `:e` (eighth), `:s` (sixteenth), dotted (`:e.`, `:h.`), and tuplets (`:q/3`).
- **Articulations:** Ties and per-tone slides (`e4~>f#4`, `@glide(38ms)`), slurs `(...)`, dynamics (`@pp`..`@ff`, `@vel(80%)`), and bar repeats (`* N`).
- **Polymetric / polychordal overrides:** A `part` may include local `meter` and `harmony` declarations (`LocalTonalScope`) while staying locked to the global `ScoreTick` clock.
- **Lyrics:** Space-delimited syllable tokens with melisma continuations (`~`) and bar separators (`|`), lowered to `SyllableSpan`s independently of slurs.

### Percussion Parts (`drums`)

```mz
part kit in verse : Drums {
  drums {
    | kick:  X . . . x . . . |
    | snare: . . X . . . X g |
    | hat:   x x o x x x o x | * 4
  }
  with humanize(time = 6ms, vel = 8%), swing(54%)
}
```

Step symbols: `X` (accent), `x` (normal hit), `o` (open/ringing hit), `g` (ghost hit), `.` or `-` (rest).

### Scoped Overrides (`override`)

```mz
override chorus#2 / gtr_rhythm [bars 7..9] {
  score {
    | [e4~>f#4 g4~>a4 b4~>c#5]:h@glide(38ms) [f#4 a4 c#5]:h | [g4 b4 d5]:w |
  }
}
```

Overrides also serve as the canonical target for `Proj` and `Opaque` surface edits from `mz desk`.

---

## 5. Lexical-`node` Synthesis (`patch`)

`patch` defines polyphonic instruments (`: Instrument`) or audio effects (`: Fx`) that lower directly to `PatchProgram` for both the `VoicePatchKernel` interpreter and Cranelift `patch_jit`, with exact `SnapshotBlob` checkpoint support.

```mz
patch warm_reed(cutoff: Freq = 1.6kHz, drive: Ratio = 20%) : Instrument {
  node lfo  = osc.sine(5.0Hz)
  node osc1 = osc.saw(note.freq * detune(+4c))
  node osc2 = osc.triangle(note.freq * detune(-4c))
  node flt  = filter.svf_lp((osc1 + osc2) * 0.5, cutoff + lfo * 140Hz, q = 0.85)
  node env  = env.adsr(18ms, 160ms, 72%, 220ms)
  out stereo(tanh(flt * (1 + drive * 2.5)) * env * note.vel)
}
```

- **Lexical state rule:** Stateful operators (`osc.*`, `noise.*`, `filter.*`, `waveguide.*`, `delay.*`) **must** be bound with `node <id> = ...` so every state slot has a stable lexical identity. `env.adsr(...)` may be bound via `node` (recommended in reusable patches) or used inline inside `out`.
- **Available operators:**
  - Stateful: `osc.sine`, `osc.saw`, `osc.square`, `osc.triangle`, `noise.white`, `filter.svf_lp`, `filter.svf_hp`, `filter.svf_bp`, `filter.one_pole_lp`, `env.adsr`, `waveguide.string`.
  - Pure: `note.freq`, `note.vel`, `note.gate`, `detune(...)`, `tanh(...)`, `clip(x, min, max)`, `stereo(x)` / `stereo(l, r)`, and arithmetic `+`, `-`, `*`, `/`.

---

## 6. Routing, Automation, & Gates

```mz
track gtr   = gtr_rhythm -> sampler.clean_strat(voice_mode = PolyLegato)
                         -> [hp(85Hz), amp.crunch(gain = 42%)] -> band_bus @ -4.5dB
bus band_bus = [comp(thresh = -14dB, ratio = 2.0, sidechain = vocal @ -6dB)] -> master @ -1.0dB

automate gtr.amp.gain in chorus#2 [bars 1..9]: 42% -> 68% smooth

gate vocal:  prosody(max_phrase = 5.5s), range(G3..F5)
gate master: lufs(-10.5LUFS .. -8.5LUFS), true_peak(< -1.0dBTP), sub_mono_corr(< 150Hz, > 0.95)
```

Built-in device IDs: `synth.studio`, `synth.drums`, `sampler.clean_strat`, `sampler.sfz`, `vocal.synth`, `fx.gain`, `fx.hp`, `fx.lp`, `fx.bp`, `fx.comp`, `fx.amp_crunch`, and `bus.stereo`.

---

## 7. Legacy Guard Diagnostics

Legacy `.muz` files and string-DSL idioms are rejected at parse time:

- `E0001`: `.muz` file extension detected — migrate source files to `.mz`.
- `E0002`: Legacy `phrase("...")` or `drum_grid("...")` detected — replace with typed `score { | ... | }` or `drums { | ... | }` blocks.
