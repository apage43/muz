# Fields and signatures

Generated from the compiler's argument tables, note records, performance rules and patch ports. Brackets mean optional, `|` separates aliases, `...` means variadic and `*` begins named-only arguments. A type without a name is positional only. `num` can require a particular dimension: e.g. use beats for score durations and seconds for performed timing. Read `bmz docs lang` for notation and `bmz devices inspect ID` for device controls, defaults and units.

## Score construction

`p.map_notes(fn(n) => { velocity: n.velocity * 0.8 })` edits written notes. `n.at` and `n.dur` are in score beats. Supply `express` as a record of numbers or lists of `[phase, value]` pairs. Keep private metadata out of exported reports.

For example, `note(C4, 1beats, velocity = 0.25).express({brightness: 0.5, tuning: [[0, 0], [0.37, 1], [1, 0]]})` separates the articulation from attack strength. Phases are fractions of the performed note, not absolute beats.
