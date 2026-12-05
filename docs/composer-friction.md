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

### Modules, Spine Scoping, & Single-File Checks

- **Single-file checks cannot resolve sibling routing, sidechain, or patch targets:**
  - *Shape:* Multi-file spine pieces where a mix/automation file rides tracks or checks targets from sibling part files, a part file outputs to a bus declared in a sibling mix file, a shared bus module keys sidechains off tracks in sibling part files, or a routing file uses patches defined in part files.
  - *Workaround:* Import sibling files (adding extra unused imports to preserve device instantiation order), move sidechain-keyed tracks/parts/patches into `spine.mz`, or rely on directory checks only.
  - *Expected:* Allow routing, sidechain, automation, and `check` targets (or explicit routing-only/forward declarations) to resolve across a spine piece during single-file checks without forcing sibling imports or moving parts into `spine.mz`.

- **Project-wide namespace collisions with aliased imports, parts, patches, and tracks:**
  - *Shape:* A spine piece where a helper module imported under an alias declares a top-level wrapper, patch, or generated data table sharing a name with a `spine.mz` binding or a `part` (`E0367`), or a local `let` instrument shares a name with a `track` (`E0327` when referencing the track).
  - *Workaround:* Rename the aliased module's wrapper/patch/table or local instrument binding even though the import alias already keeps names apart.
  - *Expected:* Keep aliased imports in their own namespace without colliding with spine or part names, and provide a way to refer to a track shadowed by a local binding.

- **Implicit spine binding across standalone imports and leftover sibling files:**
  - *Shape:* A standalone bench/test file importing a helper sitting next to a `spine.mz` gets pulled into that spine (`E0384`); a part file imported via `use` from outside its spine directory loses implicit spine names; leftover `.mz` files next to `spine.mz` silently join directory compiles; redundant `use "./spine.mz" as ...` mixes silently with implicit spine sharing.
  - *Workaround:* Move shared helpers into spine-free files, qualify spine references (`spine.x`) so files work both inside and outside the directory, and manually prune unused sibling files.
  - *Expected:* Support library-only imports without pulling in a neighboring `spine.mz`, warn on unreferenced sibling files in directory compiles, and warn or standardize on redundant explicit `spine.mz` imports.

- **Spine declarations silently shadow core builtins:**
  - *Shape:* A `spine.mz` helper sharing a name with a built-in function (for example a two-argument pitch helper named like a three-argument collection builtin) silently shadows the builtin in every part file.
  - *Workaround:* Trace the unexpected arity error at the builtin call site and rename the spine helper.
  - *Expected:* Warn or reject shadowing core builtins from `spine.mz`, or mention the shadowing spine declaration in the arity diagnostic.

- **Source-only pattern parts trigger unplayed-part warnings:**
  - *Shape:* A `part` declared solely as a shared source pattern filtered into derived/split parts that are routed to tracks.
  - *Workaround:* Drop the `part` declaration and export a `let` pattern instead.
  - *Expected:* Allow marking a `part` as source-only (or omit `W0312` when derived parts consume it).

### Language, Collections, & Note Data

- **No list membership predicate or note-tag helper:**
  - *Shape:* Pattern filters and arrangement helpers checking whether a list or `n.tags` contains a value.
  - *Workaround:* Write `any(xs, fn(v) => v == x)` or `any(n.tags, fn(t) => t == x)` at every call site.
  - *Expected:* Provide a built-in list `.contains(x)` (matching string `.contains`) and/or a `std/` predicate such as `has_tag(n, x)`.

- **No free-form typed user-metadata field on notes; `tag` vs `tags` combination order unclear:**
  - *Shape:* Parts attaching structured per-note metadata (string index, fret, chord symbol, ring flag, stroke category) to notes.
  - *Workaround:* Store structured data as positional strings in `n.tags` and query with `any(n.tags, ...)`, losing "last tag" semantics when both `tag:` and `tags:` are written.
  - *Expected:* Add a free-form typed user-metadata record field on note records (distinct from `express` instrument lanes) and document/define how `tag:` and `tags:` combine.

- **`from_notes` implicit `group` inheritance and span-end overflow:**
  - *Shape:* Notes built via `merge(proto, { ... })` from a template taken from `notes(note(...))` inherit `proto.group`, so `from_notes` silently merges simultaneous notes into one voicing taking the first note's duration; derived notes (such as release tails) starting at `from_notes(xs, span)`'s span boundary raise `E0365` at form level.
  - *Workaround:* Set `group: null` explicitly on every merged note record and append `.slice(0beats, end)` to derived-note helpers.
  - *Expected:* Warn when `from_notes` merges notes of different durations under one `group` (or assign fresh groups unless explicitly requested), and offer a clip-to-span option on `from_notes`.

- **`sort_by` rejects string keys and `group_by` drops keys:**
  - *Shape:* Sorting collections by string keys or grouping items where downstream code needs both each group's key and its elements.
  - *Workaround:* Round-trip string sorts through `index_by(xs, key)` + `keys(...)`, and recompute each group's key from its first element after `group_by`.
  - *Expected:* Accept string keys in `sort_by` and provide a key-preserving grouping helper.

- **No multi-line string literal outside `lyrics`:**
  - *Shape:* Embedding multi-line configuration or instrument-definition overlay text in `.mz`.
  - *Workaround:* Assemble the text with `join([...lines...], "\n")`.
  - *Expected:* Support a multi-line or raw string literal outside `lyrics`.

- **Velocity clamping and tick-to-seed conversion boilerplate:**
  - *Shape:* Accent/velocity-scaling helpers whose scaled values can exceed `1.0` (`E0347`), and deterministic hash/RNG helpers seeded from a note's `ScoreTick` onset.
  - *Workaround:* Wrap scaled velocities in `clamp(..., 0.0, 1.0)` and write `n.at / 1ticks` before passing an onset to `rand(...)`.
  - *Expected:* Provide a clamping velocity helper/option and a direct integer-ticks conversion or `ScoreTick`-accepting seed form.

### Score Notation, Performance, & Standard Library

- **Simultaneous same-pitch notes in `Poly` parts silently truncate the longer note:**
  - *Shape:* A `Poly` part layering a chord with an octave doubling where two notes of the same pitch share an onset with different durations.
  - *Workaround:* Split overlapping layers into separate parts or tracks so the shorter note does not cut off the longer sustain.
  - *Expected:* Preserve the longer sustain (or voice them independently), or emit a diagnostic with an opt-out.

- **Chord-degree notation cannot fold voicings into a fixed octave window:**
  - *Shape:* Repeated chord voicings (`^n_o`) that should stay folded inside one fixed register across bars with changing chord roots.
  - *Workaround:* Drop degree notation and write absolute pitches per bar, losing `* N` repetition.
  - *Expected:* Support an octave-window or closest-voicing option for degree notation.

- **Part-wide `with` defaults, note-class exemptions, and stacked `vibrato` diagnostics:**
  - *Shape:* Parts split across many `in <section>` blocks sharing one modifier list; declarations mixing pitched notes with `[:x]` percussive mutes under a declaration-wide `gate(...)`; accidental duplicate `vibrato(...)` modifiers producing interleaved bend streams.
  - *Workaround:* Repeat `with feel` on every section declaration, separate mutes from gated declarations, and audit modifier lists manually.
  - *Expected:* Support a part-level default `with` clause, a way to exempt note classes (mutes, ghosts) from a modifier, and a warning when multiple `vibrato` modifiers target the same notes.

- **Missing options on `swing`, `~>` glides, `tempo ramp`, and section-boundary spill:**
  - *Shape:* Odd-meter (`7/8`) parts using `swing` where bar-relative and beat/section-anchored grids differ; `~>` slides intended to start at the target onset rather than ending a glide time earlier; tempo ramps needing a non-linear-in-beats curve law; expression-form `part` phrases whose trailing pickup/tail crosses a section boundary.
  - *Workaround:* Hand-code beat offsets or sampled `curve(...)` tempo maps, manually adjust pre-glide note lengths, and split overflowing phrases into the following section's declaration.
  - *Expected:* Add an anchor/phase option to `swing`, an onset-aligned glide form, a curve-law option on `tempo ramp(...)`, and an explicit section-spill or pickup-to-next construct.

- **`std/strings.mz` articulation helpers always emit fixed keyswitches:**
  - *Shape:* String parts wanting the articulation marks and gate/expression shaping of `std/strings.mz` (`legato`, `spiccato`, `marcato`, `tremolo`, `pizz`, `detache`) without fixed `ks: 24..29` keyswitches.
  - *Workaround:* Re-implement all six articulation helpers locally without the `ks:` field.
  - *Expected:* Provide a keyswitch flag or keyswitch-free variants in `std/strings.mz`.

### Devices, Samplers, & Automation

- **`sampler.zones` lacks per-zone `pan`, and sampler `attack_ms` is capped at `500ms`:**
  - *Shape:* Multi-articulation kits built with `sampler.zones` needing per-piece stereo placement, and slow feedback-style swells (~1 s) on sampled sustains (`sampler.zones` / `sampler.sfz`).
  - *Workaround:* Split kit pieces across separate tracks or `kit(...)` pads for panning, and cap sampler attack at `500ms` or emulate slower fade-ins with gain automation.
  - *Expected:* Add optional per-zone `pan` to `sampler.zones` and raise the `attack_ms` ceiling on samplers.

- **Device parameter typing mismatches (`fx.delay` `ping_pong`, `fx.tape` zero-depth rates):**
  - *Shape:* `fx.delay` patches needing fractional stereo crossfeed (`0.15`, `0.25`) where `ping_pong` is typed as a boolean toggle despite the kernel interpolating `0..1`; `fx.tape` patches switching modulation off (`wow_depth = 0`, `flutter_depth = 0`) where `wow_hz` (`>= 0.05`) and `flutter_hz` (`>= 2.0`) reject `0Hz`.
  - *Workaround:* Use only `0`/`1` on `fx.delay` `ping_pong` and pass dummy non-zero rates to `fx.tape` when depth is zero.
  - *Expected:* Type `fx.delay` `ping_pong` as a `0..1` crossfeed ratio matching the kernel, and allow `0Hz` rates on `fx.tape` when modulation depth is zero.

- **Ambiguous `<track>.gain` automation target and de-clicked step curves:**
  - *Shape:* Automating `<track>.gain` on a track that also has a `gain` (`mix.gain`) insert silently targets the track fader (documented as `<track>.gain_db`); per-note gain changes using `"step"` curves click because scheduled step automation jumps instantaneously.
  - *Workaround:* Spell `<track>.gain_db` vs `<track>.gain.gain_db` manually, and write a helper that inserts short ramps after each step breakpoint.
  - *Expected:* Warn on the ambiguous two-part `<track>.gain` target when a `gain` insert is present, and provide a built-in glided/de-clicked step curve mode.
