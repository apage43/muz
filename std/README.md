# `.mz` Standard Library (`std/`)

Idiomatic `.mz` building blocks that keep core compiler primitives small and express musical policies, mix recipes, and physical-modeling instruments in clean `.mz` source:

- [`arrange.mz`](arrange.mz) — Section/bar sizing constants, transition swells, drop-out scalers, and octave doubling helpers.
- [`perform.mz`](perform.mz) — Bounded-radius (`r`) groove, humanize, pocket, strum, swing, legato, and metric accent presets.
- [`mix.mz`](mix.mz) — Gain-staging targets, mastering gate bounds, reusable FX patches (`tape_warmth`, `clean_preamp`), and vocal/guitar/bass/drum/master channel strips.
- [`vocals.mz`](vocals.mz) — Prosody phrase ceilings, vibrato presets, double-track offsets, and lexical-`node` `choir_pad` / `vocal_guide` synth patches.
- [`physical.mz`](physical.mz) — Waveguide and modal physical-modeling instruments (`plucked_nylon`, `steel_acoustic`, `electric_finger_bass`, `struck_mallet`, `resonant_bell`).
- [`woodwinds.mz`](woodwinds.mz) — Breath- and reed-modeled woodwinds (`concert_flute`, `warm_clarinet`, `expressive_oboe`, `bassoon_reed`).
- [`strings.mz`](strings.mz) — Solo and ensemble bowed/plucked strings (`solo_violin`, `solo_cello`, `chamber_ensemble`, `pizzicato_strings`).
