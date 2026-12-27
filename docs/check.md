# Commands, checks and delivery

Use `bmz COMMAND --help` for the exact options available in this build. Quote repeated occurrences, e.g. `'reply#2'`. `PATH` can be a piece, directory or isolated part file. A directory check is not the sum of isolated checks: assumed buses and missing siblings change what you hear.

## Read, edit and diagnose

```sh
bmz tokens < study.mz
bmz fmt --check study.mz
bmz eval study.mz --json
bmz eval study.mz 'notes(line)'
bmz trace study.mz --node lead --section 'reply#2' --event 0 --json
bmz eval study.mz --events --json --frames 24000:48000 --sample-rate 48000 --block-size 256
bmz check study.mz --inventory --json
bmz check study.mz --json
```

`tokens` reads all of stdin, including whitespace, comments and incomplete tokens. Spans count UTF-8 bytes and exclude the end. `fmt` without `--check` rewrites the specified files or directory; save a copy before a broad formatting pass. `eval` inspects a piece or evaluates one expression in its scope. Check `assertions` and `failing_checks`: a failed musical assertion is still inspectable. `trace` indexes events from zero. `eval --events` shows absolute frames, block offsets and gestures before device translation; starting mid-note chases controls, not audio history. Read `unsupported` before treating a trace as complete.

`--inventory` is a separate non-executing resource report. `--resources FILE` writes an inventory alongside a normal check. Read missing, substituted, silent, unpinned and uncached inputs separately. Redaction of paths is not anonymity: names or phonemes may identify the work. Do not publish private reports.

## Gates

```mz fragment
check span(line) == 4beats
check lead: range(C4..A4), monophonic(0.03125beats)
check master: true_peak(< -1dBTP, scope = any), lra(0LU .. 16LU)
check master: ltas(2kHz .. 4kHz, <= 0dB), sub_mono_corr(< 150Hz, > 0.9)
check lead: stem_null(< -100dB, scope = "reply#2")
```

- `check BOOL` asserts structure. Static checks also evaluate performed pitch `range`, overlap `monophonic` with tolerance, vocal `prosody(max_phrase = 5.5s)`, variable-speed sample `overrun` / `sample_overrun`, and `zone_coverage`. A covered key may still need velocity, CC or switch conditions. Disambiguate layered parts with a track ID.
- `check PATH --audio` renders exactly at 48 kHz. `--section NAME#N`, `--baseline`, `--save-baseline` or `--reference` also request audio. Scope `full` applies to a whole render, `section` to section checks, `any` to either; a quoted name or occurrence selects matching section checks. Test the full piece too. `<` differs from `<=`; a range checks both limits.
- Acoustic gates cover integrated `lufs` (BS.1770), loudness range `lra`, 4× intersample `true_peak`, peak-to-RMS `crest`, band energy `ltas`, mid/side `ms_ratio`, low-frequency correlation `sub_mono_corr`, and stereo residual RMS `stem_null`. Silence is not a good loudness reading. A residual below a limit is not necessarily identical PCM.
- `--reference TARGET=FILE.wav` requires a corresponding `stem_null` rule. Repeat once per target. Use equal-length, aligned stereo 48 kHz references; a missing option leaves a check Unverified, an unreadable required file stops the run and a length mismatch fails. Use the same section or full render for both sides.

```sh
bmz check study.mz --audio --save-baseline base.json
bmz check study.mz --audio --baseline base.json --json
bmz check study.mz --audio --section 'reply#2' --json
```

The JSON gate report is an **array**, not the saved baseline object. Read `gate_id`, `target`, `section`, `analysis`, `value`, `baseline_delta`, `status` and `severity`. `Failed` breaks the check. `Unverified` lacks evidence. `Warned` needs attention. `Passed` satisfied a rule. `Measured` gives information without an acceptance limit (including master `telemetry.lufs` and `telemetry.true_peak_dbtp`). Non-finite readings may be strings such as `"-inf"`; never turn them or a null delta into zero. Compare like targets, algorithms, windows, settings and decoded references. A changed threshold alone need not invalidate the delta. See `bmz docs skills` for a complete A/B procedure.

## Render and capture

```sh
bmz render study.mz --receipt -o mix.wav
bmz render study.mz --section 'reply#2' --only lead --profile -o passage.wav
bmz render study.mz --frames 24000:48000 --preview -o sketch.wav
bmz stems study.mz --buses --format wav -o taps --json
bmz stems study.mz --only lead --format both -o player
```

- `render` writes a stereo mix (default `PIECE.wav`); `--only` selects contributing tracks or pads. `stems` captures outputs without removing the other inputs. It defaults to tracks and both formats; request `--buses` for tracks plus buses including master, **or** `--only` for named taps. WAV names are `ID.wav` and `bus_ID.wav`. Do not add wet buses back to their source tracks and call it a null test.
- WAV defaults to 48,000 Hz, 32-bit float. `--sample-rate` accepts 8,000–384,000 Hz, `--bit-depth` 16 (dithered), 24 (integer) or 32. WavPack is float. `--tail SECONDS` overrides decay. `--frames START:END` is half-open in output frames, instead of `--section`. Exact ranges restore compatible state or replay the necessary history; the last section includes export decay. `--preview` starts cold roughly a second earlier, reattacks held notes and can miss tails. Never use it for approval or checks.
- With no explicit tail, the last release runs until the master has stayed below −90 dB for half a second, up to the automatic decay limit. Stems share that boundary so they remain aligned. Set the score's `tail` or use `--tail` for a fixed duration.
- `--fresh` bypasses stem reads; `--fresh-vocals` separately regenerates external singing. `--interpreted` selects the patch interpreter. `--profile` adds timings; parallel device times overlap. `--receipt` writes a render sidecar named `FILE.wav.receipt.json`. Use new filenames and retain the WAV and sidecar together. `--json` returns the export report for either command. Inspect scope, source identity, frames, rate, tail, cache decisions, realization, warnings and file hashes.

## Sessions and sound providers

`bmz desk PATH` starts the full graphical application. `bmz daemon status PATH --json` inspects a project session. Use `bmz daemon PATH` to serve, `bmz daemon stop PATH` or `bmz daemon restart PATH` when idle. Forcing a busy session can interrupt others. Where offered, `--daemon` requires a compatible session and `--no-daemon` requests standalone operation; neither takes a lease from its current owner. See `bmz docs desk` for controls, ownership and recovery.

`bmz note`, `request`, `stage`, `changes` and `apply` work with durable project records. Without `--change`, normal reads use saved source. Use `changes preview PATH --change ID` to inspect a draft. `eval`, `check`, `render` and `stems` accept `--change ID[,ID...]` in review order. `apply ID --path PATH --as-reviewed FILE.wav.receipt.json` is a publication, not a listening vote. For retries use the original `--op-id` with unchanged arguments. See `bmz docs skills` before editing.

`bmz devices list --json` enumerates built-ins. `bmz devices inspect ID` shows parameters, aliases and units. `devices list --scan PATH`, `devices inspect PATH --class ID` and `devices state PATH --load INPUT --out OUTPUT` can run native code. `bmz vocals PATH --track TRACK --warm` prepares phrases without writing takes; use `-o DIRECTORY` instead of `--warm` to export, `--fresh` to regenerate. A configured singer failure stops the job unless explicitly allowed on render, stems or audio checks with `--allow-vocal-fallback`. A substitute is not approval of the intended singer. See `bmz docs packs` for configuration.

Plan a migration with `bmz migrate OLD --plan --json`, then use `bmz migrate OLD --into NEW` with a new destination. Inspect `NEW/.bmz/migration.json`, recheck dependencies and listen before adopting. Retain the original for rollback.

## Exit and report conventions

0 success; 1 failed gate, noncanonical `fmt --check` or refused strict export; 2 usage; 3 compilation; 4 execution or I/O. Warnings alone do not mean failure. Read stdout separately from progress and warnings on stderr. JSON command errors carry `error.code` and `error.message`; failed checks and strict losses retain their domain reports. A successful scan or export alone cannot certify playback.
