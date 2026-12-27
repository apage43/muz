# Standard library · editable `.mz` recipes

Use `use "std/patterns.mz" as rhythm` and call `rhythm.euclidean(...)`. A module's imports do not become your imports. Examples work with the executable alone. The index below is generated from the shipped declarations (omitting underscore-prefixed helpers); check a local override separately.

```mz
piece pulses
use "std/patterns.mz" as rhythm
meter 4/4
tempo 128bpm
form a:1
tail 0s
let phrase = rhythm.euclidean(3, 8, pitch = C4, step = 0.5beats)
part pulse : Poly = phrase
track clicks = pulse -> synth.studio() -> master @ -14dB
check span(phrase) == 4beats
check len(notes(phrase)) == 3
```

Save as `pulse.mz`, run `bmz check pulse.mz` and inspect `bmz eval pulse.mz 'notes(phrase)'`. For a larger exercise run `bmz check std/selftest.mz` from the installed `share/bmz` directory.

## Choose a module

- **arrange**, **patterns**, **voicings**: place layers at beat offsets, fit cycles, build Euclidean patterns, invert, spread and lead chords. Preserve minimum span to retain rests.
- **perform**, **gestures**, **piano**, **vocals**: preset modifier lists, bend and expression curves, pedal controls, hand splits, vocal phrasing, take and seed. Check the actual player's timing and lane support.
- **strings**, **woodwinds**: persistent players. Write winds at concert pitch, one `MonoLegato` line per solo player. A slur continues the air; zero pressure stops it. Check range, divisi, register, fingering and release by ear. The separate concert harp and **physical** waveguide bows and bores are experimental.
- **synthesis**, **wavetables**, **physical**: patches, banks and excitation models. Keep table-building inputs fixed. Compare isolated notes and transitions in context.
- **mix**, **automation**, **slicer**: strip and rack recipes, cutoff windows, onset and grid slicing. Resolve sample dependencies before computing slices.
- **checks**, **selftest**: reusable predicates, targets and library exercises. A target preset is not a universal mastering standard.

## Which copy is loaded?

For reserved `std/` and `packs/` imports BMZ checks `BMZ_STD_DIR` (legacy `MZ_STD_DIR`), the installation's `share/bmz` next to `bin`, executable ancestry, `$XDG_DATA_HOME/bmz`, `$XDG_DATA_HOME/mz`, then its embedded modules. The default data home is `~/.local/share`. Point `BMZ_STD_DIR` at a directory containing `std` and `packs`, or directly at `std` for standard modules. A different project file shadowing a library import triggers `E0370`: rename it or explicitly import `./std/...` for a project-local fork. Inspect `membership.files` in `bmz eval PATH --json`.
