# `muz2` (`mz`) Documentation

- [Architecture Specification](architecture.md) — `.mz` concrete syntax, Three-Layer Core (`S → P → G`), bidirectional `put` lenses, unified `muz-render` pipeline, four-tier `RenderHorizon`, `#![no_std]` `muz-rt`, multi-client `mz-daemon`, and crate topology.
- [`.mz` Language Reference](language-reference.md) — Module layout, dimensional units, `FormSpine`, first-class `Pattern`/`Instrument`/`Fx`/`Rack`/`Kit`/`Curve` values, modal `score`/`drums`/`harmony` notation, lexical-`node` `patch` synthesis, 42 built-in devices, routing, automation, and `check` rules.
- [`mz` CLI, Rendering, Verification, & Interchange](cli-and-gates.md) — Subcommands, exit statuses, exact section renders, four-tier `RenderHorizon` caching, unified static and acoustic verification (`mz check` / `mz check --audio`), `DAWProject --strict`, `Muz2.clap`, and XDG paths.
- [`mz desk` & Collaboration Reference](desk-and-collaboration.md) — Native GPU studio companion, `.muzdesk/` ULID store, bidirectional `Iso`/`Proj`/`Opaque` lenses, lease-fenced `mz-daemon` CAS operations, and telemetry.
- [Composer Friction Protocol & Live Log](composer-friction.md) — Guidelines and active log for language or engine friction encountered while composing.
- [`mz desk` Out-of-Process Live Engine Plan](desk-engine-process-plan.md) — Tabled (not scheduled) plan to move the desk's live playback engine into its own process.
