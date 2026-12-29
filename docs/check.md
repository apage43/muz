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

`tokens` includes whitespace, comments and incomplete tokens. Spans count UTF-8 bytes and exclude the end. Source errors also include one-based `line` and `column` (Unicode characters), a short `token` and, where relevant, related call sites. `fmt` without `--check` rewrites files; save a copy before a broad pass.

`eval DIR 'len(rows)'` can find a unique binding in an active directory member after ordinary lexical lookup. Ambiguous names list their owners; select a member file explicitly. File probes don't import sibling definitions. For a pattern or part in another member, probe and check the **directory**. Inspect `assertions` and `failing_checks` even when `eval` succeeds. On a failed conjunction, look in `detail.Assertion.clause`; `all` can supply a zero-based `element.index`, value and source, and `disjoint` an `overlap` pair with section, bar and beat.

`trace --node TRACK` indexes events from zero. `start` and `written_end_frame` (`end`) describe the notation at 48 kHz. `release_frame` is the performed note-off, not the end of the effect tail. Four beats at 120 BPM from zero with half gate end on paper at 96000 but release at 48000.

For a helper-generated note, compare the pitch source and call site with the shared constructor before editing. Copy the printed `--span START:END` to `bmz note PATH --add "..." --section 'reply#2'` to anchor the **written** event. Use `--target` with a source file such as `glass.mz`, not the track name. A displaced or overlapping performance can sound outside that interval.

`eval` separates held notes interrupted at the voice limit (`held_steals`) from reuse after note-off (`released_reuses`). A released voice may still have a tail. The `stolen` array retains both kinds of slot replacement for compatibility: filter on `held` before counting interrupted notes. Compare the track's actual realization, not just the generic part.

`eval --events --json` shows absolute frames, block offsets and gestures before device translation. `--frames START:END` is half-open at the requested rate. Without a limit, `unbounded` is true and `end_frame` is one frame past the last event or ramp endpoint, or zero if none. `has_events` is false for a valid window that emitted nothing. Starting mid-note chases controls, not audio history. Inspect `unsupported` before treating a report as complete.

`--inventory` is a separate non-executing resource report. `--resources FILE` writes an inventory alongside a normal check. Read missing, substituted, silent, unpinned and uncached inputs separately. Redaction of paths is not anonymity: names or phonemes may identify the work. Do not publish private reports.

`eval PATH 'plugin("keys", p7 = 50%)' --json` describes the **request**, not the host. `alias`, `instance_id` and `params` show explicit settings (`p7` is `0.5`); stepped choices need not be fractions. This does not read a preset, resolve parameter labels or run the processor. Paths and private state are omitted. Use `devices list` for built-ins, `devices inspect fx.lp` for a low-pass filter, and `devices inspect ALIAS` and inventory for installed resources. Check the render receipt for what actually ran.

## Gates

```mz fragment
check span(line) == 4beats
check lead: range(C4..A4), monophonic(0.03125beats)
check master: true_peak(< -1dBTP, scope = any), lra(0LU .. 16LU)
check master: ltas(2kHz .. 4kHz, <= 0dB), sub_mono_corr(< 150Hz, > 0.9)
check lead: stem_null(< -100dB, scope = "reply#2")
```

- `check BOOL` asserts structure. Static checks also evaluate performed pitch `range`, overlap `monophonic` with tolerance, vocal `prosody(max_phrase = 5.5s)`, variable-speed sample `overrun` / `sample_overrun`, and `zone_coverage`. A covered key may still need velocity, CC or switch conditions. Disambiguate layered parts with a track ID.
- For sustaining WAV, FLAC and WavPack zones, `sample_overrun` uses decoded length and rate, adjusted for playback pitch. An octave up consumes the recording twice as fast. Missing or damaged input isn't proof of sufficient length. One-shot playback and key coverage are separate questions.
- `check PATH --audio` renders exactly at 48 kHz. `--section NAME#N`, `--baseline`, `--save-baseline` or `--reference` also request audio. Scope `full` applies to a whole render, `section` to section checks, `any` to either; a quoted name or occurrence selects matching section checks. Test the full piece too. `<` differs from `<=`; a range checks both limits.
- Acoustic gates cover integrated `lufs` (BS.1770), loudness range `lra`, 4× intersample `true_peak`, peak-to-RMS `crest`, band energy `ltas`, mid/side `ms_ratio`, low-frequency correlation `sub_mono_corr`, and stereo residual RMS `stem_null`. Silence is not a good loudness reading. A residual below a limit is not necessarily identical PCM.
- `--reference TARGET=FILE.wav` requires a corresponding `stem_null` rule. Repeat once per target. Use equal-length, aligned stereo 48 kHz references; a missing option leaves a check Unverified, an unreadable required file stops the run and a length mismatch fails. Use the same section or full render for both sides.

```sh
bmz check study.mz --audio --save-baseline base.json
bmz check study.mz --audio --baseline base.json --json
bmz check study.mz --audio --section 'reply#2' --json
```

The JSON gate report is an **array**, not the saved baseline object. Read `gate_id`, `target`, `section`, `analysis`, `value`, `baseline_delta`, `status` and `severity`. `Failed` breaks the check. `Unverified` lacks evidence. `Warned` needs attention. `Passed` satisfied a rule. `Measured` gives information without an acceptance limit (including master `telemetry.lufs` and `telemetry.true_peak_dbtp`). Non-finite readings may be strings such as `"-inf"`; never turn them or a null delta into zero. Compare like targets, algorithms, windows, settings and decoded references. A changed threshold alone need not invalidate the delta. See `bmz docs skills` for a complete A/B procedure.

`Skipped` means the declared scope did not match this audio run. `detail.Skipped` gives the required scope and optional name; `value`, `analysis` and `baseline_delta` are null. It is neither a pass nor an unavailable measurement. Run the corresponding full or section check. A track rule measures that signal, not the downstream mix of a `render --only` command.

`--save-baseline` omits skipped rules so Rust `mz` can read the file. The live report still lists them. Keep that report separately if you need the reasons a rule did not run.

## Render and capture

```sh
bmz render study.mz --receipt -o mix.wav
bmz measure mix.wav --section 'reply#2' --window first=0:24000 --json
bmz render study.mz --section 'reply#2' --only lead --profile -o passage.wav
bmz render study.mz --frames 96000:120000 --preview -o sketch.wav
bmz stems study.mz --buses --format wav -o taps --json
bmz stems study.mz --only lead --format both -o player
```

- `render` writes a stereo mix (default `PIECE.wav`); `--only` selects contributing tracks or pads. `stems` captures outputs without removing the other inputs. It defaults to tracks and both formats; request `--buses` for tracks plus buses including master, **or** `--only` for named taps. WAV names are `ID.wav` and `bus_ID.wav`. Do not add wet buses back to their source tracks and call it a null test.
- WAV defaults to 48,000 Hz, 32-bit float. `--sample-rate` accepts 8,000–384,000 Hz, `--bit-depth` 16 (dithered), 24 (integer) or 32. WavPack is float. `--tail SECONDS` overrides decay. `--frames START:END` is half-open in output frames, instead of `--section`. The last section includes export decay.
- `render --section` and `render --frames` use exact history by default, like a Desk bounce. They restore compatible state or replay the necessary history. For a rough audition, `--preview` starts cold about a second before the range, reattacks held notes and can miss tails. This differs from a live Desk seek, which starts at the cue itself. Never use a preview for approval or checks.
- With no explicit tail, the last release runs until the master has stayed below −90 dB for half a second, up to the automatic decay limit. Stems share that boundary so they remain aligned. Set the score's `tail` or use `--tail` for a fixed duration.
- `--fresh` bypasses stem reads; `--fresh-vocals` separately regenerates external singing. `--interpreted` selects the patch interpreter. `--receipt` writes `FILE.wav.receipt.json`; retain it with the WAV. `--json` returns the report. `reviewable: false` does not mean unplayable: `review_reasons` lists each restriction, such as `only`, `frame_range`, `profile` or an opaque processor. **Exact** describes history, not approval.
- `--profile` measures processing without checkpoint or stem reuse. A late exact excerpt may replay from frame zero. `cache.history_frames` counts preceding frames, not just the requested window. Parallel timings overlap. Leave profiling off for repeat auditions and approval.
- Read `cache.reasons` and `cache.stems[].reasons` independently of audio warnings. `writer_busy` means another writer held that slot; `stored: false` does not invalidate the printed audio. `budget` reports required, available and limit bytes. For large sessions set `BMZ_STEM_MEMORY_MB` (1–4096, default 256 MiB shared by hits and captures) and `BMZ_STEM_STORE_MB` (1–16384, default 1024 MiB per native or plug-in store) before launching the renderer or daemon. One object is still limited to 1 GiB.

### Measure a print, not another performance

`bmz measure FILE.wav` checks the adjacent render receipt and meters the complete printed master without opening the project, running devices or starting a session. Repeat `--section NAME#N` for complete occurrences recorded in `sections`, or `--window LABEL=START:END` for unique, possibly overlapping half-open **absolute score frames at the print rate**. A final occurrence includes printed decay. For an older receipt without occurrences, supply frames or measure the entire file.

`metrics` contains the nine master observations per window, with the label in `section`. Compare both `file_sha256` and `receipt_sha256` when sharing results. Integer WAVs are measured **after** clipping and dither, not from the pre-quantization PCM hash. This checks the file against the supplied receipt, not the source, authenticity of its labels or review eligibility. It does not run score rules or substitute for `--as-reviewed`.

Integrated loudness needs a complete 400 ms block (19,200 frames at 48 kHz). For a shorter attack, compare **RMS and true peak**, not LUFS. The table gives stereo RMS in dBFS; the loudness rows keep `"NaN"` and supply `detail.WindowTooShort.block_frames` and linear `rms` in JSON. A complete window below the loudness gate reads `"-inf"` LUFS instead. Use a longer passage to judge loudness range.

## Sessions and sound providers

`bmz desk PATH` starts the full graphical application. `bmz daemon status PATH --json` inspects a project session. Use `bmz daemon PATH` to serve, `bmz daemon stop PATH` or `bmz daemon restart PATH` when idle. Forcing a busy session can interrupt others. Where offered, `--daemon` requires a compatible session and `--no-daemon` requests standalone operation; neither takes a lease from its current owner. See `bmz docs desk` for controls, ownership and recovery.

Start a handoff with `bmz note PATH` (list notes) and `bmz changes list PATH`. Without `--change`, reads use saved source. Run `bmz changes preview PATH --change ID`, then compare `bmz render PATH --receipt -o saved.wav` with `bmz render PATH --change ID --receipt -o trial.wav`. Use `bmz check PATH --change ID --audio` for score rules and `bmz measure trial.wav` for the print. `bmz apply ID --path PATH --as-reviewed trial.wav.receipt.json` publishes that change; it is not a listening vote. For retries use the original `--op-id` with unchanged arguments. See `bmz docs skills` for listening requests and A/B review.

To change a shared binding, run `bmz stage` without a scope first. Review every affected control and bus input. Use `--local` to detach one control where possible. To move several controls together, repeat the same command with `--linked --review-id ID` from that preview, even if all the faders start at the same level. A changed set of readers needs a fresh preview.

For a guarded edit, `bmz changes list PATH --json` gives two valid `--expected-revision` values. Use the numeric `revision` to notice intervening project operations (including notes), or `tree_digest` to require the same score contents. A score digest cannot tell you whether someone replied to a note. Reopen and review intervening work on a conflict.

**Review range and edit scope are different.** A section receipt certifies just that occurrence. A level, device or whole-part edit can affect the whole piece. A pinned Sketch change can also affect other sections when another part reuses the passage. Review a full `render --change ID --receipt` without `--section`, or explicitly approve the wider effect with `--acknowledge-whole-piece` alongside the section receipt. That flag never authorizes a pinned edit in a different occurrence. Include the same flag and `BMZ_PATCH_TUNING` setting on retries.

Replaying the mix checks the reviewed audio, not the original machine’s cache history. The receipt’s `cache_claims: "unverified"` applies to cache hits, misses and freshness, not to the PCM or file hashes.

`bmz changes list PATH --all --json` remains available if the score is broken. Read `source_error`; pending `applicability` is `unknown`, not current, and `stale` is null. Repair the score before previewing, rebasing, discarding or applying a draft.

`bmz devices list --json` enumerates built-ins. `bmz devices inspect ID` shows parameters, aliases and units. `devices list --scan PATH`, `devices inspect PATH --class ID` and `devices state PATH --load INPUT --out OUTPUT` can run native code. `bmz vocals PATH --track TRACK --warm` prepares phrases without writing takes; use `-o DIRECTORY` instead of `--warm` to export, `--fresh` to regenerate. A configured singer failure stops the job unless explicitly allowed on render, stems or audio checks with `--allow-vocal-fallback`. A substitute is not approval of the intended singer. See `bmz docs packs` for configuration.

Plan a migration with `bmz migrate OLD --plan --json`, then use `bmz migrate OLD --into NEW` with a new destination. Inspect `NEW/.bmz/migration.json`, recheck dependencies and listen before adopting. Legacy WAVs and their receipt files are archival evidence, not BMZ approvals. Retain the original for rollback.

## Exit and report conventions

0 success; 1 failed gate, noncanonical `fmt --check` or refused strict export; 2 usage; 3 compilation; 4 execution or I/O. Warnings alone do not mean failure. Read stdout separately from progress and warnings on stderr. JSON command errors carry `error.code` and `error.message`; failed checks and strict losses retain their domain reports. A successful scan or export alone cannot certify playback.
