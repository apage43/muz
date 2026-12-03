# `.mz` Language Reference

`.mz` is a statically typed, unit-checked musical score, performance, synthesis, and routing language built on a lossless concrete syntax tree (CST). Comments (`// ...`) and formatting trivia are preserved by `mz fmt` and excluded from semantic hashes (`SourceSpanTable`), so comment edits trigger zero semantic re-evaluations.

---

## 1. Module Structure, Qualified Imports, & Pure Evaluator

A piece can live in a single `.mz` file or a spine-first directory (`spine.mz` plus independent part files such as `drums.mz`, `bass.mz`, `lead.mz`).

```mz
piece polyrhythm_etude
use "std/mix.mz" as mix
use "std/perform.mz" as perf
use "packs/virtuosity_drums.mz" as vdrums

asset kit_sfz = "virtuosity-drums/assets/Programs/02-full-kit.sfz"
```

| Construct | Purpose |
| --- | --- |
| `piece <ident>` | Declares the piece identifier (required in `spine.mz` or single-file pieces). |
| `use "<path>" [as <alias>]` | Imports definitions from `std/`, `packs/`, or sibling modules (`alias.sym` or bare). |
| `asset <ident> = "<path>"` | Module-header asset binding resolved relative to the project or `$XDG_DATA_HOME/mz/packs/`. |
| `let <ident> [: <Type>] = <expr>` | Pure value binding (constants, records, arrays, patterns, curves, FX chains, devices). |
| `fn <ident>(<params>) [: <Type>] = <expr>` / `{ ... }` | Reusable helper function supporting default and named args, lambdas `fn(x) => expr`, and pure evaluation. |

Pure `.mz` expressions support records (`{ k: v }`, `r.k`, `r[k]`, `{ ...a, k: v }`, `merge`, `keys`, `values`, `has`), arrays (`[a, b]`, `xs[i]`, `xs[a..b]`, `[...xs, y]`, `len`, `map`, `fold`, `filter`, `flat_map`, `range`, `sort_by`, `group_by`, `index_by`, `flatten`, `concat`, `zip`, `enumerate`), conditionals (`if ... { ... } else { ... }`), math/musical builtins (`min`, `max`, `abs`, `clamp`, `sin`, `cos`, `tan`, `atan`, `atan2`, `tanh`, `exp`, `exp2`, `log`, `ln`, `log2`, `sqrt`, `pow`, `floor`, `ceil`, `round`, `midi_to_hz`, `hz_to_midi`, `db_to_lin`/`gain_of`, `lin_to_db`/`db_of`, `detune`), JSON and vocal-score helpers (`json_encode`, `part_lyrics`), continuous `curve([[pos, val], ...], "linear"|"smooth"|"step")`, procedural IR builders (`plate_body_ir`, `modal_ir`, `minphase_ir`), and audio analysis builtins (`audio_info`, `audio_onsets`).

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
| `Bpm` | `bpm` | Tempo and tempo curves |
| `Semitones` | `st`, `c` | Pitch offsets and cent detune (`+4c`, `-12st`) |
| `ScoreTick` | `ticks`, `beats` | Exact rational time at `CANONICAL_PPQ = 960,000` ticks/quarter |
| First-Class Roles | `Pattern`, `Instrument`, `Fx`, `Rack`, `Kit`, `Curve`, `Chain` | Composable values returned by `let`/`fn` and spliced into parts/tracks |

---

## 3. `FormSpine` Declarations

`FormSpine` establishes the piece-wide timeline, pickup/anacrusis, optional export tail ring-out duration, meter map (including mid-section changes), tempo map (constant, linear ramp, or multi-point `curve(...)`), key signature, and harmonic progression:

```mz
pickup 1beats
tail   3.5s
meter  4/4, bridge#1: 7/8, verse#1 [bar 3]: 5/4
tempo  124bpm, outro#1: ramp(124bpm -> 98bpm)
key    E minor
form   intro:4 verse:8 chorus:8 bridge:4 chorus:8 outro:4

harmony verse  = | Em7 | Cmaj7 | G | D/F# | * 2
harmony chorus = | Cmaj7 | D6 | Em9 | Bm7 | * 2
```

- **Key modes (`KeyMode`):** `major`, `minor`, `dorian`, `phrygian`, `lydian`, `mixolydian`, `locrian`.
- **Occurrence indexing:** Repeated form sections are addressed as `verse#1`, `verse#2`, `chorus#2`, etc.
- **Harmony bars:** Structured `ChordSpec` symbols support triads, extended chords, slash bass (`D/F#`), bar repeat multipliers (`* 2`), and `#{expr}` interpolation.
- **Read-only `FormSpine` reflection:** Pure `.mz` expressions in any module can query the compiled piece timeline and harmony without duplicating bar math:
  - `section(name)` -> `{ name, id, start, end, span, bars, start_bar, end_bar, beats_per_bar, bpm }` (`start`, `end`, `span` are typed `Beats`; unknown section names fail compilation listing valid sections).
  - `sections()` -> list of section records in `form` order.
  - `at(section_name, bar = 1, beat = 1)` -> typed `Beats` position (`section.start + (bar - 1) * beats_per_bar + (beat - 1)`), supporting positional (`at("chorus", 2, 3)`) or named arguments.
  - `harmony(section_name, octave = 4)` -> list of `{ at, local_at, dur, symbol, root, bass, tones }` chord records extracted directly from `harmony <section_name> = | ... |`.

---

## 4. First-Class `Pattern` Values, `score`, `drums`, `lyrics`, & `override`

Both `score { | ... | }` and `drums { | ... | }` are first-class `Pattern` expressions usable directly inside `part` blocks OR inside `let`/`fn` helpers, and spliceable via `#{expr}`:

```mz
use "std/voicings.mz" as voicings
use "std/patterns.mz" as pat

let motif = score { | [^1 ^3 ^5 ^7]:h | }
let arp_line = pat.arpeggiate(voicings.drop2(motif), [0, 2, 1, 3], 0.5beats)
  .express({ brightness: [[0.0, 0.3], [1.0, 0.85]] })

part lead_arp : Poly = arp_line
```

- **Programmatic builders & combinators:** `note(pitch, dur, velocity = ...)`, `rest(dur)`, `chord(pitches, dur, ...)`, `seq([...])`, `stack([...])`, `drums(lanes, span = ..., voices = ...)`, `.gate(ratio)`, `.express({ brightness, pressure, expression, tuning })`, `.tag(...)`, `.transpose(st)`, `.repeat(n)`, `.slice(start, end)`, `.shift(beats)`, `.map_notes(fn(n) => ...)`, `.flat_map_notes(...)`, `.filter_notes(...)`, `.with(...)`, `span(pat)`, `notes(pat)`, `from_notes(xs, span)`, `disjoint(a, b)`, `no_notes_in(pat, start, end)`.
- **Bar lengths:** each bar of a `score` block should fill one bar of the meter. A shorter bar is padded with silence and a longer one pushes the rest of the block late; both raise warning `W0301`. A single note, chord or rest may be held for several whole bars. A bar containing a `#{...}` splice may also span any whole number of bars, and is not checked in a piece that uses more than one meter. In a `score` value outside a part block, a longer bar matching another declared meter is accepted.
- **Lyrics:** syllables of `lyrics "..."` are handed to notes in order. `~` (or `_`) gives the previous syllable one more note, and `|` moves on to the next bar. A tied or slurred note with no syllable left for it (at the end, or before a `|`) continues the previous one. Any other difference between the counts raises warning `W0302`. Write `|` at every barline to have the warning name the exact bar; without them it can only name where the notes or syllables ran out. Pattern-built vocals (`vocals.sing`) are not checked.
- **Voice modes:** `Poly`, `Mono`, `MonoLegato`, `PolyLegato`, `Drums`, `Vocal(voice = "...", mode = Melody|Rap|Spoken|Choir)`.
- **Articulations & gestures:** Ties/glides (`e4~>f#4`, `@glide(38ms)`), slurs `(...)`, dynamics (`@pp`..`@ff`, `@vel(80%)`), `@palm_mute`, `@staccato`, `@pizz`, `@slur`, `@ks(key)`, `@cc(cc, val)`, `@bend(st)`, and performance modifiers via `with humanize/swing/groove/displace/rubato/flam/roll/dynamics/pedal/releases/vibrato/slur`.
- **Scoped overrides:** `override chorus#2 / gtr_rhythm [bars 7..9] { score { ... } }` serves as both a concise arrangement edit and the canonical target for `Proj`/`Opaque` `mz desk` surface lenses.

---

## 5. Lexical-`node` Synthesis & Custom FX (`patch : Instrument` / `: Fx`)

`patch` defines polyphonic instruments (`: Instrument`) or stereo audio effects (`: Fx`, reading `audio.in_l` / `audio.in_r`) lowered to `PatchProgram` for both `VoicePatchKernel` and Cranelift `patch_jit`, with exact `SnapshotBlob` checkpoints and optional `oversample(2)` / `oversample(4)`:

```mz
patch warm_reed(cutoff: Freq = 2.1kHz) : Instrument {
  oversample(2)
  node half_p = clamp(0.5 * recip(max(note.freq, 80Hz)), 0.0002s, 0.025s)
  node bore   = delay.read(half_p, max_s = 0.03s, interp = "allpass")
  node back   = filter.one_pole_lp(bore, cutoff) * -0.95
  node flow   = shape(note.vel * 0.85 - back * 2.0, [[-1, -0.4], [0, 0], [0.5, 0.35], [1, 0]], adaa = true)
  delay.write(bore, back + flow, feedback = 1.0, damping = 0.0)
  out stereo(tanh(filter.one_pole_hp(bore, 300Hz)) * env.adsr(25ms, 120ms, 86%, 160ms))
}
```

- **Context signals:** `audio.in_l`, `audio.in_r`, `note.freq`, `note.target_freq`, `note.vel`, `note.gate`, `note.age`, `note.brightness`, `note.pressure`, `note.expression`, `note.tuning`, `note.expr(slot)`, `song.beats`, `song.seconds`, `tempo`, `sample_rate`, `keys_held(gap = 50ms)`.
- **Stateful `node` operators:** `osc.sine/saw/square/triangle`, `osc(wave, freq, duty, fm, phase)`, `noise.white`, `wavetable(frames, freq, position, warp_mode, warp)`, `shape(src, points, adaa = true)`, `bow_junction(...)`, `resonator(input, freq, decay)`, `waveguide.string(...)`, arbitrary feedback closure `delay.read(...)` + `delay.write(dl, input, ...)`, `filter.svf_lp/hp/bp`, `filter.one_pole_lp/hp`, `filter.allpass1`, `filter.notch`, `env.adsr`, `env.mseg`, `slew`, `hold`, `zone_reader`.
- **Tempo-synced LFO & pure math:** `lfo.sync(rate_beats, wave = "sine"|"saw"|"square"|"triangle", phase = 0.0)`, `sin`, `cos`, `pi`/`tau`, `clamp`, `abs`, `recip`, `exp2`, `log2`, `sqrt`, `tanh`, `clip`, `detune`.

---

## 6. Routing, Automation, 40 Built-In Devices, & `check` Rules

```mz
use "std/mix.mz" as mix

let gtr_chain = [mix.hp(85Hz), amp.crunch(gain = 42%), mix.widen(1.25)]

track gtr   = gtr_rhythm -> sampler.sfz("unreal/...", { max_voices: 256 })
                         -> gtr_chain -> band_bus @ -4.5dB, pan = -0.35, sends = { verb_aux: -12dB }
bus band_bus = [comp(thresh = -14dB, ratio = 2.0, sidechain = vocal @ -6dB)] -> master @ -1.0dB

automate gtr.amp.gain in chorus#2 [bars 1..9]: 42% -> 68% smooth
automate verb_aux.gain = curve([[0beats, -96], [16beats, -12], [20beats, -96]], "step")
mute [band_bus, verb_aux] during (at("chorus#2", 8, 4), at("outro", 1, 1))
mute [band_bus] during window(at("bridge", 4, 4), at("chorus#2", 1, 1), ramp = 0.08beats, floor_db = -76dB)

check bass:   monophonic(1/32beats), range(Eb1..Eb2)
check vocal:  prosody(max_phrase = 5.5s), range(G3..F5)
check master: lufs(-10.5LUFS .. -8.5LUFS), true_peak(< -1.0dBTP), sub_mono_corr(< 150Hz, > 0.95)
check disjoint(verse_lead, chorus_lead)
```

### Multi-Pad `kit(...)` Routing, Sidechains, & Beat-Synced Time FX

- **Per-pad `kit(...)` chains:** Each pad in `kit({ pad_name: { source, midi_note, gain_db, pan, choke_group, fx, sends } })` accepts any instrument source (`patch()`, `sampler.zones(...)`, `sampler.sfz(...)`, `synth.*`, or a sample path), optional per-pad `fx:` insert chains, and post-fader per-pad `sends:`.
  - Simple patch/sample kits without per-pad FX, sends, zone sources, or per-pad taps stay on the single-kernel `synth.kit` fast path.
  - Kits with per-pad FX, sends, non-patch sources, or `<track>.<pad>` taps compile cleanly to per-pad chains summing into `<track>.kit_sum` with deterministic cross-pad `choke_group` note truncation, per-pad sidechain taps (`sidechain: drums.kick`, `mix.duck(key = drums.kick)`), and per-pad automation (`drums.kick.eq.gain_db`, `drums.kick.gain_db`, `drums.snare.send.room`).
- **Shared blackout / mute windows:** `mute [target_a, target_b, ...] during (start, end)` or `during window(start, end, ramp = 0.08beats, floor_db = -76dB)` splices a click-free unity mute stage ahead of each target's fader, composing orthogonally with existing `automate target.gain_db` curves. Pure curve-level composition is also available via `std/automation.mz` (`window`, `blackout`).
- **Beat-synced FX parameters:** `fx.delay` (`time` / `time_s`) and `fx.stutter` (`slice` / `slice_s`) accept typed `beats` durations (e.g. `0.75beats`, `1/4beats`) automatically converted to seconds from the piece tempo, while raw seconds (`0.25s`, `250ms`) remain supported.
- **External CLAP/VST3 plugins (`plugin(...)` / `clap(...)` / `vst3(...)`):** Accept `{ state, state_nih_json, offline, params, bend_range, keyswitch_mode, legato_notes, sidechain }`.
  - `params` accepts both numeric CLAP IDs (`p<u32>`) and human parameter names resolved at load time (`MainThreadHost::resolve_param`).
  - `state_nih_json` automatically frames a UTF-8 JSON document with the 8-byte little-endian `u64` length prefix required by `nih-plug` CLAP plugins (e.g. `json_encode(...)` + `part_lyrics(part)`).
  - `automate <track>.<plugin>.<ParamName_or_pID>` resolves parameter names and `p<u32>` keys against the loaded plugin descriptor at runtime.
  - Per-note `.express({ volume, pan, expression, tuning, vibrato, brightness, pressure })` lowers to per-note `CLAP_EVENT_NOTE_EXPRESSION` events, while `legato_notes: true` lowers slurred `NoteGlide` transitions to overlapping legato `NoteOn`/`NoteOff` pairs for sequential-syllable or monophonic legato synths.

### Canonical 40 Built-In Devices

> **Experimental:** the physically modeled orchestral instruments (`synth.bowed_string`, orchestral `synth.waveguide` voices, `std/strings.mz`, `std/woodwinds.mz`) do not yet sound convincing. Do not use them in compositions; use sampled orchestral instruments (`packs/sonatina.mz`, `packs/vsco2.mz`).

- **Instruments & Samplers (8):** `synth.studio`, `synth.drums`, `synth.waveguide`, `synth.kit` (`kit(...)`), `sampler.clean_strat`, `sampler.sfz` (`sampler.sfz(...)`), `sampler.dir`, `sampler.zones` (`sampler.zones(...)`), plus `vocal.synth` and hosted `plugin(...)`.
- **Mix, Dynamics, & Routing (12):** `bus.stereo`, `fx.gain` (`gain_db`, `invert`), `fx.hp`, `fx.lp`, `fx.bp`, `fx.eq` (`bell`/`low_shelf`/`high_shelf`/`notch`), `fx.dynamic_eq`, `fx.comp` (downward + upward compression, `knee_db`, `mix`), `fx.limiter` (lookahead true-peak), `fx.gate`, `fx.transient`, `fx.rack` (`rack(branches, mods = [...])`).
- **Time, Space, Modulation, & Color (19):** `fx.delay`, `fx.reverb`, `fx.convolution` (file or `plate_body_ir`/`modal_ir`/`minphase_ir`), `fx.spring`, `fx.chorus`, `fx.allpass`, `fx.pitch_shift`, `fx.freq_shift`, `fx.sympathetic`, `fx.granular`, `fx.stereo`, `fx.rotary`, `fx.amp_crunch`, `fx.drive`, `fx.tape`, `fx.bitcrusher`, `fx.envelope_filter`, `fx.morph_filter`, `fx.stutter`.

---

## 7. Legacy Guard Diagnostics

Legacy `.muz` files and superseded constructs emit clear migration diagnostics:

- `E0001`: `.muz` file extension detected — migrate source files to `.mz`.
- `E0002`: Legacy `phrase("...")` or `drum_grid("...")` detected — replace with typed `score { | ... | }` or `drums { | ... | }` blocks.
- `E0120`: Legacy `gate <target>:` verification declaration detected — migrate to `check <target>:` (`gate` is reserved for DSP `note.gate`, note-duration `gate(...)`, and `fx.gate`).
