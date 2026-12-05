# Helper Scripts (`scripts/`)

Standalone Python utilities supporting external singing-voice synthesis and hosted CLAP/VST3 plugin `.state` preset authoring for `mz`:

- [`mz_vocal_worker.py`](mz_vocal_worker.py) — SoulX-Singer JSON-stdio worker adapter accepting both `muz2`'s `VocalSynthRequest` (splitting phrases, rendering on GPU with lock serialization, and stitching cached track WAVs under `$XDG_CACHE_HOME/mz/vocals/`) and Protocol v2 phrase-batched requests.
- [`juce_state.py`](juce_state.py) — Byte-exact wrap/unwrap/check utility for JUCE plugin `.state` containers (`VC2!` for OrbitCab, `VstW`, `sub3` for Surge XT, and raw XML).
- [`pianoteq_state.py`](pianoteq_state.py) — Captures, wraps, and verifies Pianoteq VST3 component `.state` presets using `$XDG_CONFIG_HOME/mz/plugins.json` aliases (`--preset`, `--fxp`, `--inspect`); the plugin frames and re-saves each state through `mz devices state`.
