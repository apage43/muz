# Sample packs and plugin wrappers

The embedded `.mz` modules describe instruments, settings and calibrations. They do **not** contain a sample vault, plugins, licensed presets, singer weights or prompt audio. `bmz docs std` explains module search order. The generated index below lists the shipped interfaces, not what is installed on this machine.

```mz
piece switches
use "packs/sonatina.mz" as orch
let move = orch.cc_dynamics(64)
check move.cc == 1
```

This checks a controller helper without loading an instrument. To hear a wrapper, route an appropriate part through e.g. `orch.violins_1()` and make the underlying programs available. Run `bmz check PATH --inventory --json` before allowing external execution, then `bmz check PATH` and an exact short render. Read missing and unverified rows; compiling a helper is not an audible qualification.

## Local assets

Keep sample paths and SFZ includes in their supplied relative layout. BMZ looks in the project and in `packs/` under `$XDG_DATA_HOME/bmz` then `$XDG_DATA_HOME/mz` (default data home `~/.local/share`). For example a `sonatina/assets/...` reference belongs under `bmz/packs/sonatina/assets/...` in data home. Use a separate root for your own recordings. Verify the actual playing range, velocity, switches and release, not just file existence.

- **karoryfer**: bass and guitar zones, onset offsets, stereo selections and releases. Preserve the calibrated preroll.
- **sonatina**: orchestral SFZ programs, notation and performance variants, CC1 dynamics, CC21 vibrato and keyswitch helpers. Match controls to the chosen program.
- **unreal**: paired guitar takes, down/up, muted and release sets. Keep independent round robins rather than duplicating one take left and right.
- **virtuosity_drums**: mapped kit, room and overhead microphones, alternate programs and hat chokes. Check phase and summed level before layering microphones.
- **vsco2**: sampled strings, winds, brass and percussion with fractional roots, offsets and gains. Do not round calibrated roots; audition shorts and expressive variants separately.
- **plugins**: hosted CLAP/VST3 wrappers and parameter helpers. Configure the aliases before rendering. A session capture in Desk is not a saved preset.

## Configuration and trust

`BMZ_PLUGIN_CONFIG` points to the only `plugins.json` to use. Otherwise aliases are looked up in `$XDG_CONFIG_HOME/bmz/plugins.json`, `$XDG_CONFIG_HOME/mz/plugins.json`, then the project (default configuration home `~/.config`). Keep relative plugin and preset paths relative to the configuration that declares them. `bmz devices inspect ALIAS --json` runs the chosen processor; use `--class` when necessary. For stepped VST3 parameters, `normalized_steps` is the number of intervals from 0 to 1. For example, four intervals give 0, 0.25, 0.5, 0.75 and 1. CLAP steps use the device’s own units. Only inspect trusted modules. Isolation limits crashes, not malicious code.

`BMZ_VOCAL_CONFIG` selects vocal configuration; otherwise check project `vocals.json` and `voices.json`, then the `bmz` and `mz` XDG configuration directories. These are singer/backend and voice settings, not plugin aliases. `BMZ_VOCAL_BACKEND` chooses a backend. For voices without a profile, put `VOICE.wav` or `VOICE.flac` in `BMZ_VOCAL_PROMPTS_DIR` or, by default, under `$XDG_CONFIG_HOME/bmz/voices` or `$XDG_CONFIG_HOME/mz/voices`.

`BMZ_VOCAL_CACHE_DIR` selects a cache base; BMZ separates its own project phrases and formants below `bmz/vocals`. It does not reuse `MZ_VOCAL_CACHE_DIR` as writable storage. Use `BMZ_VOCAL_CACHE_MAX_BYTES` for external phrases (`0` disables caching; a legacy-only `MZ_VOCAL_CACHE_MAX_BYTES=0` means the default budget). `BMZ_FORMANT_CACHE_MAX_BYTES` separately limits built-in previews. Do not count a preview as the chosen external take.

Desk reads repeated `--root` arguments, then `default_library` and the `libraries` array in `$XDG_CONFIG_HOME/bmz/desk.toml` (legacy `mz/desk.toml`), then colon-separated `BMZ_LIBRARY`. Use absolute paths or `~/…`. For `BMZ_STD_DIR`, `BMZ_LIBRARY`, `BMZ_PLUGIN_CONFIG`, `BMZ_VOCAL_BACKEND`, `BMZ_VOCAL_CONFIG`, `BMZ_VOCAL_PROMPTS_DIR`, `BMZ_VOCAL_CACHE_MAX_BYTES` and `BMZ_PROFILE`, prefer the BMZ spelling over the corresponding `MZ_` compatibility setting.

`BMZ_PROFILE=offline`, `full`, `1` or `audition` adds node timing to the exported render. To measure the player separately, run `bmz desk PATH --check-engine --json` with the same variable: `offline` runs the graph unpaced, `full` or `1` streams to the end, `audition` also checks the audition path, and `play` or `seek` measures that action alone. No speaker is required.

`BMZ_DAEMON` names the absolute path of a BMZ executable to launch for a supervisor, **not** an attachment mode. Normally use the installation's own `bmz`. The old `MZ_DAEMON` may refer to an incompatible program and is deliberately not launched. Select a compatible, owner- or root-owned executable, not a symlink or a group/world-writable file. `--daemon` and `--no-daemon` still choose whether a command must use or avoid a session.
