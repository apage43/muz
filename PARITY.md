# BMZ · Can it replace Rust mz?

**Use BMZ on migrated copies only. Keep Rust and the originals.** The owner approved that scope after an attended blind comparison, not bulk migration, a default switch or Rust retirement. Every eligible local score matched Rust’s full and chased events and complete MIDI export. All 12 historical audio differences now match bit-for-bit even with playback from frame zero. These are **stepped** tuning comparisons; smooth remains the default. Some DAW devices and physical recovery remain open.

The [original matrix](SURFACE.md) defines the journeys. See the [current 97-row assessment](#current-surface), [Instant seek](#instant-seek) for live Desk playback and [G7d measurements](#g7d-remaining-compatibility) for the corpus and DAW results. Previous results remain for comparison: [G7c](#g7c-composer-trials-and-audio-retest), [G7b](#g7b-desk-navigation-and-upgrades), [G7a](#g7a-play-seek-and-freeze), [G6d](#g6d-attended-cutover), [G6c](#g6c-production-rehearsal), [G6b](#g6b-daily-desk) and [G6a.1](#g6a1-repair-qualification).

[Reproduced blockers](#reproduced-blockers) · [Measurements](#compatibility-measurements) · [Inventory](#inventory-and-execution-evidence) · [Installation](#installation-and-isolation) · [Desk](#desk-evidence) · [Repair order](#order-of-work) · [97-row ledger](#reading-the-coverage-ledger)

## Instant seek

Desk has one live seek behavior. It reuses matching prepared audio when available. Otherwise it starts at the cue, restoring held notes, pedal, switches, bends, expression and automation without processing the preceding four seconds. A fresh attack can sound different and earlier reverb or delay tails can be absent. Plug-in setup, delay compensation and the first output block still take time. Use a bounce or an ordinary render for full history.

Repeated the [G7d playback sequence](#playback-on-the-two-hosted-scores) with `c4cbcab567`, the same 32 pinned files, 48 kHz, 256-frame render blocks and a paced silent sink. **Milliseconds to consumed audio**, one run per score. The jumps to quarter 64 were outside the prepared audio. The first consumed 480-frame block contained signal on both scores.

| Score | Rust seek, G7d | BMZ seek, G7d | BMZ Instant | Repeat from zero | Mute / restore |
|---|---:|---:|---:|---:|---:|
| H, 31 tracks | 1,619 | 3,106 | 978 | 19.0 | 60 / 60 |
| P, 22 tracks | 1,943 | 2,244 | 258 | 19.3 | 241 / 241 |

Across 36 seconds after the jump on H and four on P, no missing frames, producer starvation or sink underruns were reported. These are not whole-song, hardware latency or waveform comparisons.

In native Desk, a held CLAP note sounded once at frames 768,000, 1,536,000 and 0 with the corresponding beat and bar on the first processing block. Three jumps during a stalled plug-in start delivered only the last cue. `check-engine` exercised off-grid jumps, loop restarts and compensated paths at 480- and 512-frame periods with zero pre-cue audio work. For a separate delay fixture at frame 864,013, live signal began on the first frame; the normal export replayed from zero and explicit `--preview` began at 815,872. All 64 detached Rust event-schedule probes matched.

## G7d Remaining compatibility

### Scores, events and MIDI

Built the Rust reference offline with its locked dependencies (checkout `ae8dd053cf00a928e9c5866eed1e480638947d09`) and rebuilt the matching comparison tools. That reference accepted 12 more targets than the older installed Rust binary. Compared read-only local inputs, with existing assets only. The 3,179 targets are **415 directory entry points and 2,764 files**, not 3,179 independent compositions. A rejection by Rust does not count as a BMZ pass.

| Comparison | Matched | Excluded or untested |
|---|---:|---|
| Static outcomes and diagnostics | 2,245 | 155 rejected by Rust, 779 without the required reference assets |
| Written and performed projections | 3,024 | 155 rejected; not an equality claim about all JSON fields |
| Complete schedule, 48 kHz / 256 frames | 3,024 | 155 rejected; 29,278,304 events per engine |
| Chased schedule, 44.1 kHz / 127 frames, `[150001, 250123)` | 3,024 | 155 rejected; 331,864 events per engine, including 42,759 attacks |
| Complete Standard MIDI Files | 3,024 | 155 rejected; all 343 directory and 2,681 file exports byte-identical |

Eight formerly rejected inputs required fixes to language evaluation, including nested callbacks. Six chased comparisons hit wall-clock limits under load; all matched in isolation, one with the deadline raised from 60 to 300 seconds. No ranges, event ordering or tolerances changed. The MIDI comparison decoded **9,200,473 messages**, including 9,146,033 channel messages and 2,882,582 positive-velocity note-ons. This tests the exchange file, not the DAW mixer or a vendor’s interpretation of MIDI.

Use `tools/check-projects.py`, `tools/check-events.py` (also `--midi`) and `tools/check-schedule.py` with the matching detached reference. Compare `--sample-rate 44100 --block-size 127 --frames 150001:250123` separately from the full schedule. Use `BMZ_PATCH_TUNING=stepped` for historical timing and PCM comparisons. Do not change the normal audition setting to make those comparisons.

### Deterministic audio

`tools/check-corpus-audio.py` with `--frames 24000 --packs VAULT --builtin-vocals`, separately with `--onset`, `--busy` and `--release`, 48 kHz / 256 frames. The onset pass extends a silent prefix through a later attack when possible. Counts are per **comparison**, not whole-piece nulls.

| Window | Bit-identical | Within tolerance only | Outside tolerance | Stereo frames |
|---|---:|---:|---:|---:|
| Opening or first audible attack | 1,079 | 161 | 0 | 89,561,439 |
| Busy passage | 1,068 | 171 | 0 | 29,736,000 |
| Last release | 1,023 | 217 | 0 | 29,760,000 |
| Total | 3,170 | 549 | 0 | 149,057,439 |

Omitted 50 single-source directory aliases. Of 3,129 targets per pass, 155 failed reference compilation, 75 lacked assets, 685 used external processors and 973 lacked a renderable part or form. One opening was silent, the busy pass had one missing attack and one silent window, and one target lacked a release. No external singer or opaque plug-in is credited with deterministic PCM parity here. No time shifting or gain matching. Limits include RMS 2e−6, peak 2e−5, correlation ≥0.999999 and at most one frame of edge error.

**From zero, not preview:** `--only-from REPORT --exact` replayed the same absolute windows with their complete preceding history. The [historical 12](#audio-limits-still-open) on ten targets (one onset, nine busy, two releases) and all three windows on each of the eight newly accepted targets matched bit-for-bit: 36 comparisons, 864,000 stereo frames. This does not turn the other bounded windows into full-history tests.

### Bitwig Studio 6.0.11 and older sessions

Imported the archives, saved as native projects, closed and reopened them, then captured the output digitally through JACK2 at 48 kHz / 1,024 frames. These are signal and readback checks, not listening votes.

- **Recall:** the [G6d automated mix](#bitwig-studio-6011) now matches the correct fresh import across 210,000 onset-aligned stereo frames on native reopen and repeat. A lane starting at zero must restore its initial 1,800 Hz value, not the last played 1,200 Hz point. A later-starting lane correctly kept the base value but changed 64 frames late in this host. Bitwig’s re-export still described working instruments as effects.
- **Routing and switches:** stepped dB and linear return levels were within 0.000063 of the expected normalized gains. The detector instructions survived in project and track notes; **reconnect sidechains manually**. Eleven notes, including short and held switches, round-tripped within 0.000001 beat. With saved BMZ presets the reopened audio matched 210,000 frames. Without presets both instruments disappeared despite the notes surviving. An external class without a preset is reported as approximate and refused in strict mode; a refusal preserves the old destination. Note survival does not prove a particular vendor articulation.
- **MZDS v1:** [recover into a new file](docs/architecture.md#recovering-an-older-muz2-dawproject). One archive recovered 2/2 devices and 14 controls, retaining 477 notes; the other recovered 15/17 devices and 62 controls, retaining 1,593 notes. All 17 recovered states survived native recall and re-export. The other two custom patches have no verified parameter schema. Recovery refuses them by default; `--keep-patches` preserves their bytes and old identifiers, **not their sound**. Neither archive contained a reference recording.
- **Sounding recovery:** fresh and reopened captures matched for 220,000 and 288,000 frames respectively, the latter for the recoverable subset only. A fractional negative host position at the first drum hit had changed the noise seed. The second session still differed on stop/start without reopening (peak 0.00007221, RMS 0.00000203). This compares recovered sessions to themselves, not to an unavailable historical print.

### Playback on the two hosted scores

Same [G7a sequence](#g7a-play-seek-and-freeze), fresh roots and 32 pinned source and state files. Release engines, 48 kHz, 256-frame render blocks, paced silent output in 480-frame periods. First includes opening; repeat follows two seconds of playback, pause, return to zero and a 100 ms wait. Seek after another two seconds to quarter 64, with the full four-second pre-roll. **Rust / BMZ, milliseconds to consumed output**, except where noted. One run per engine, not a device latency distribution.

| Score | First | Repeat | Fast seek | BMZ mute / restore | Short frames, Rust / BMZ |
|---|---:|---:|---:|---:|---:|
| H, 31 tracks | 4,434 / 3,786 | 20.6 / 19.0 | 1,619 / 3,106 | 60 / 60 | 75,744 / 0 |
| P, 22 tracks | 1,830 / 1,954 | 18.5 / 19.0 | 1,943 / 2,244 | 239 / 241 | 91,552 / 0 |

**Rust’s seek time is still the target.** H took 4,607 ms in G7a, 3,392 ms with concurrent preparation and audio-only opening here, and 3,106 ms after overlapping unrelated native work with hosted returns. P has a single hosted source in the first wave and showed no material speedup. A held seek still costs wall time. After the seek, observed 36 seconds on H and four on P, not complete songs. BMZ had zero missing frames, producer starvation and sink underruns; the longest gaps between advances were 10.60 and 10.39 ms. Rust reported 158 and 191 underruns during the seeks. Mute and restore are BMZ-only confirmations at consumption, not just command acknowledgments.

Both mixes produced signal. An isolated single-note VST3 control was silent on **both** engines with the factory setting and local presets. It does not establish instrument recall or safe reuse of opaque processors. Uncovered seeks still start clean instances. Serial and parallel Fast controls with a late native branch and a keyed hosted return matched through the sink. Separate delayed attacks on a 4× patch and a studio voice retained their release tails and matched the earlier renderer across 307,200 frames each.

## Current surface

One entry per original journey: **40 Scoped, 41 Partial, 8 Changed, 5 Gap, 2 Extra, 1 Open**. Scoped means evidence for the cases named, Partial means a material dimension still needs qualification, Gap means a known missing behavior, Changed is a different contract, Extra goes beyond Rust and Open awaits acceptance. None implies a migration vote. A test or source reference alone identifies a discriminator, not an attended result. Tool names below omit `tools/check-` and `.py`.

### Commands

| Journey | Status | Evidence and boundary |
|---|---|---|
| `tokens` | Scoped | G6a matched 183,321 public tokens. Writing covers byte spans, empty and incomplete buffers, not editor recovery. |
| `fmt` | Scoped | Shared formatted bytes matched in G6a. Writing checks comment retention, repeated formatting and refusal on unsafe input. |
| `eval` | Partial | G7d compares written/performed projections, not the entire topology JSON. G7c distinguishes a held interruption from released reuse. |
| `check` | Partial | G7d compares static outcomes/codes where Rust can check. Skipped resources do not establish acoustic parity. |
| `render` | Partial | G6c’s complete 186 s print matched the BMZ recording. G7d’s Rust comparisons use stepped tuning, not the smooth default. |
| `stems` | Partial | G6a.1 exercised warm crop invalidation in both edit orders. Record covers WAV, WavPack, taps and ranges, not every daemon combination. |
| `devices` | Partial | G6d installed CLAP/VST3 state and explicit rebind reproduced PCM; external descriptor JSON remains BMZ-specific. |
| `vocals` | Changed | G6c/d reused and exported 96,000 frames of CPU singing without fallback. Cache warming is not adoption; ambiguous or occupied takes are refused. |
| `desk` | Partial | G7b exercised library-first navigation. See D2, D10 and D11 for transport and physical-device limits. |
| `daemon` | Changed | G7b exercised same-installation idle replacement and late-client refusal. Project leases and jobs are not the Rust RPC protocol. |
| `note` | Scoped | Review checks anchored notes, attachments and retries. CLI positions are frames; a media ID does not prove the audio is available. |
| `request` | Changed | G6d reopened a sealed neutral answer. Blind choices use public ordinals, not private IDs; Rust audio remains labelled unverified. |
| `stage` | Scoped | G7d decision rejects missing or obsolete approval for equal linked gains, including a third reader. See C2 for control reach. |
| `apply` | Changed | Review receipts bind publication to ordered edits and scope. G7c’s pan edit reprinted byte-identically; an ID alone is not approval. |
| `changes` | Scoped | Changes checks conflicts, broken-score applicability and history. G7d exposes the compiled tree digest on the ordinary list too. |
| `dawproject` | Partial | G7d checks editable exports, strict refusal and complete MIDI independently. X1–X5 identify receiver and state limits. |
| `import midi` | Partial | Interchange verifies selected track/channel, both readable edges, overlapping unisons and no overwrite. Not an all-track project import. |
| `docs` | Scoped | G6a matched 24 names and nine reference topics; docs checks aliases, generated signatures and unknown topics, not all prose. |

### Authoring, performance and sound

| Journey | Status | Evidence and boundary |
|---|---|---|
| L1 | Scoped | G6a.1 restored multiline lyrics and all 18 rejected opens. Incomplete-input recovery is a different test. |
| L2 | Partial | G6a.1 restored helper imports and resolver priority; G6d moved closures. Conflicting imported clocks need a paired test. |
| L3 | Partial | G7d exercises generated collections and bounded expansion; `muse/recursion_tests` separates call depth. Seed and memo eviction parity is unproved. |
| L4 | Partial | G6b and changes preserve cents, semitones, kHz and percent spellings. Not exhaustive capture or curve-dimension equivalence. |
| L5 | Partial | G7c exercised mixed grids and G7d compares scheduling. Late inferred harmony and nonlinear tempo inversion need independent controls. |
| L6 | Scoped | G7d paired a raw degree above 127 over B: both written window and `in_range` fold to MIDI 71 before the bounds check. |
| L7 | Partial | Notate covers endings, grace and sibling glides. Mixed muted/gliding chords with annotated rests need comparison. |
| L8 | Scoped | G7d paired local 3/4 overrides inside 4/4, including a clipped final bar, reversed/empty ranges and an invalid 8/4 selection. |
| L9 | Partial | G6a.1 restored reused and derived parts. Pattern lookup tests cover dependencies; signed starts and clipped easing need cross-engine controls. |
| L10 | Partial | Writing checks generated releases with syllable ownership. Nested pure modifiers are not exhaustively paired. |
| L11 | Partial | G6a.1 restored section vocal modes; G7c distinguishes held steals. Shared-part target permutations remain. |
| L12 | Partial | G7c traced a constructor, pitch, call and placement. Cold/warm relocated tables and gain-only edits need joint coverage. |
| S1 | Partial | G6a.1 accepted mixed patch arguments. Front-end fixtures cover ports, lists and mapped state, not every unit/expansion refusal. |
| S2 | Gap | `patch/src/ops.blood` accepts expression indices through 255; direct kernels expose eight slots. Nonzero high slots are not equivalent to Rust’s interpreter. |
| S3 | Partial | Audio compatibility includes string expression and chase; `voices/string_tests` defines upper-register checks. Physical transition listening remains separate. |
| S4 | Partial | G7d CLAP controls distinguish wind note-off velocity from pressure and choke. Overlapping slurs and physical controllers remain separate. |
| S5 | Partial | G7a sampler and G7c stereo probes cover selected PCM. Not a complete spectral slicing or alias-rejection comparison. |
| S6 | Partial | G6a.1 and G7c covered SFZ, stereo and filters. Numbered sustain, fallback and vendor libraries are not universally qualified. |
| S7 | Scoped | Routing compatibility distinguishes named output from fader. G6d verified a mixed main/send return; DAW detector routing remains manual. |
| S8 | Partial | G6b held stutter and G7a consumed mix changes have controls. Compare beat/second delay sweeps and live trim separately. |
| CAT | Scoped | G6a matched 43 native IDs and 248 slots. Kernel probes are selected audible changes, not every parameter/state combination. |

### Rendering and collaboration

| Journey | Status | Evidence and boundary |
|---|---|---|
| R1 | Gap | Startup latency can settle. A mid-print change still stops an exact export rather than performing Rust’s bounded restart. Live playback is separate. |
| R2 | Partial | G6a.1 fixed stale clipped-ramp prints. A hit restores PCM ranges, not arbitrary DSP state; exact misses can replay from zero. |
| R3 | Scoped | G7d distinguishes bounded preview from exact history. The preview origin stays on a 256-frame grid and is not gate evidence. |
| R4 | Changed | G6c’s 8,928,416-frame WAV matched the take. Publication uses exclusive partial files, not a crash-atomic multi-stem transaction. |
| R5 | Partial | G6a.1 sibling-pad invalidation and G7a relocation/cancelled refreeze worked. Eviction under active playback is not fully qualified. |
| R6 | Scoped | G6c independently checked file and PCM hashes. Unverified cache history, opaque execution and captured-stem replay do not confer review credit. |
| R7 | Scoped | G6a.1 closed two false successes; G7d compares eligible static checks. Generic sample checks and routed checks have different inputs. |
| R8 | Partial | G6c public acoustic checks passed. Output streams, reference WAVs load whole; long-reference memory and meter equality remain open. |
| R9 | Scoped | G6a.1 mixed, plain and silent baselines crossed both ways. Skipped rows remain in live reports, not stored baselines. |
| R10 | Scoped | Resources distinguishes access from playback and empty from missing. A readable file proves neither preset identity nor successful hosting. |
| C1 | Partial | G6c/d retained old decisions and media without rebinding revisions. Attachment IDs alone cannot establish retrievability. |
| C2 | Gap | G7d guards linked direct gains with the impact ID. Direct `let` and patch-default edit targets still have less reach than Rust’s lens. |
| C3 | Scoped | G6b reopened degree/velocity/held edits; G7c revised only a second occurrence. Gate-only crossings may ring; they are not trimmed. |
| C4 | Scoped | Decision requires full review or explicit wider consent. A pinned occurrence mismatch still fails. Reproducing bytes is not a listening vote. |
| C5 | Scoped | G6d’s 624,303-frame blind ending matched at −21.98 LUFS and reopened offline. Cross-engine alignment remained unverified. |
| C6 | Partial | G6b exercised paused switching and local X reveal. Played credit on physical outputs still needs qualification. |
| C7 | Changed | G7b guarded idle upgrades. A pre-handoff supervisor still needs explicit restart; this is not Rust service compatibility. |
| C8 | Scoped | G7b acquired transport without an edit lease. G6b rejected a changed retry payload; operation IDs are explicit, not automatic retries. |
| C9 | Partial | G6a.1 guarded loaded membership and providers through recovery. Journal phase stops are not power-loss tests; xattr-bearing edits are refused. |

### Desk and qualification

| Journey | Status | Evidence and boundary |
|---|---|---|
| D1 | Partial | G7b library search, return and focus; G6b draft recovery. Capture through save and split needs a continuous session. |
| D2 | Gap | G6b preserved loop/cue. `session/writing.blood` still tears down the sink on compatible different-path switches; gapless consumption is unproved. |
| D3 | Scoped | G6b pinned three simultaneous tones and navigated both ways. G7c traced gestures; not every source family was compared. |
| D4 | Scoped | G6b reopened pitch/velocity/held edits. Lab auditions staged pitch; a gate crossing need not trim a ringing voice. |
| D5 | Scoped | G6b exercised docked Keys, focused typing and simultaneous editing. The shared limiter requires an eligible live graph. |
| D6 | Partial | G6b checked selective capture and undo. A physical capture → edit → replay still needs an attended run. |
| D7 | Partial | G7b reached strip 32 with Master pinned. G7a measured mute/gain through consumption; nonmaster strips still expose one peak. |
| D8 | Scoped | G7a froze a 137 s strip during playback, preserved prior bytes on cancellation and tested retry. The source is saved notes plus live mix, not Lab drafts. |
| D9 | Scoped | G6b kept pinned A through edits and recovery. G7a reused a relocated take. Bounce is capped at 600 s including release. |
| D10 | Changed | [Instant](#instant-seek) is the only live seek behavior. No historical audio replay on fresh jumps; both hosted scores beat the G7d Rust seek times. Exact history remains separate from live transport. The 600 s selection limit remains. |
| D11 | Partial | G6d exercised software ALSA and USB stream removal. Physical controller/interface interruption and audible recovery are still required. |
| D12 | Scoped | G7a separates missing frames, producer starvation and sink underruns. Pulse counters can be unavailable; unknown is not zero. |
| D13 | Partial | G6c retained a dirty roll through sink/host/task loss in one window. Not whole-process crash containment. |
| D14 | Scoped | G6b covered fallback navigation; G6c/d reused a CPU phrase without fallback. Not whole-piece or GPU singing proof. |
| D15 | Extra | G6b followed native patch ports back to source. Inspector fixtures cover shared tone and sibling focus; uncalled definitions lack independent visual qualification. |
| D16 | Extra | Inspector feedback tests distinguish stale, historical, frozen and failed readings. Paired backend invariance is not established. |
| SCENE | Partial | G6b exercised 20 scenes at two sizes; G7b reviewed matched views. Not every adverse state or high-DPI combination. |
| Q1 | Scoped | G6c moved both Linux profiles, isolated headless and exercised a private display. Not a separate clean GPU machine. |
| Q2 | Scoped | G6c measured the ring, an injected shortage and a 1,029-event CLAP burst without callback heap/locks. Deadline statistics are diagnostic. |
| Q3 | Scoped | G6c read back track 48/event 2,048 at 800×560. Journal interruption/retry is not a physical power-loss test. |
| Q4 | Scoped | Decision exercises local/linked review, stale readers and identical reopen. G6c kept unsaved work; these were separate exercises. |

### Hosts, handoff and stewardship

| Journey | Status | Evidence and boundary |
|---|---|---|
| H1 | Scoped | G6c/d installed CLAP/VST3 mixed-rig cold/warm/rebind PCM. G7d distinguishes successful hosting from a particular instrument sounding. No universal vendor claim. |
| H2 | Scoped | G6c independent 0.25/0.75 captures survived editor restore. Explicit rebind matched and swapped state did not; capture alone is not persistence. |
| H3 | Partial | G6a.1 restored multiline/section voice cases. G6c verified one CPU phrase, not every profile and articulation. |
| H4 | Scoped | G6c tested interrupted batches, legacy/v3 and CPU reuse. No GPU worker qualification. |
| H5 | Scoped | G6c/d exercised corruption, mixed fallback and no-fallback reuse. Opt-in recovery is limited to failed voice groups, not setup errors. |
| X1 | Partial | G7d verified switch notes, stepped sends and native project recall. Sidechains need reconnection; missing external presets can leave editable notes silent. |
| X2 | Scoped | G7d compares complete SMFs and guards authored bend-sensitivity edits. Channel sharing and timing losses remain explicit. |
| X3 | Gap | Selected notes and both readable edges are checked. Rust also exposes all named tracks, numeric controllers and RPN-scaled bends; BMZ counts rather than imports those gestures. |
| X4 | Scoped | Interchange compares refusal reports and prior bytes, including a reserved RPN and unrecoverable external presets. Receiver behavior is a separate question. |
| X5 | Partial | G7d qualified two-rate CLAP chains and recovered 17 v1 built-ins. No support inferred for Rust’s optional MZSB continuation or schema-less patches. |
| O1 | Scoped | G6d installed and embedded revisions agreed across two roots and three executables. Writing checks shadows and overrides, not every binding. |
| O2 | Partial | Resources covers six wrappers and G6c/d used installed devices. Unavailable calibrated banks remain unverified. |
| O3 | Scoped | G6c/d retained media and decisions and verified rollback. Old settings and approvals remain inactive; this is not adoption consent. |
| O4 | Scoped | G6c’s 11 public pieces and decision passed acoustic checks. Current static checks alone do not renew listening evidence. |
| O5 | Partial | Skills distinguish tick/frame timing; G7c exercised real edits, not every published recipe. |
| O6 | Partial | G6c/d relocated Linux profiles and tested installed devices and a singer. Not a foreign runtime or comprehensive vendor helper test. |
| O7 | Changed | Affected-consumer selection, measurement smoke and private gates supplement release checks. Paced timing is not an equivalent profiler API. |
| CUT | Open | G6d included blind listening, rollback and installed hosts. Retain Rust until historical sessions, physical controller/interface recovery and the owner’s cutover decision are addressed. |

## G7c Composer trials and audio retest

**Writing and handoff.** Independent authors used BMZ alone to write three original pieces: an expressive 3/4 trio, a six-part 7/8 arrangement and a split 6/8 project. Fresh collaborators traced and revised one gesture without changing its helper, rewrote only a second occurrence, and applied a pan change against a reviewed full render. The first two edits preserved audio before the intended entrance. The pan edit affected the whole player, including its tail into the next section; reopening reproduced the reviewed WAV byte-for-byte.

Both editions passed all 20 declared checks each. All six fresh stereo prints matched the corresponding authors’ audio at 48 kHz. Native Desk opened, switched and played all three scores, including a seek into the second occurrence. A paced silent sink verifies transport, not listening approval or hardware recovery.

**Reading the evidence.** `bmz trace` separates a note’s constructor, pitch source, caller and placement, with a written frame span distinct from performed release. `bmz eval` distinguishes interruptions of held notes from reuse after note-off. For an attack shorter than 400 ms, use RMS and peak rather than claiming an integrated loudness reading. See [checking and reviewing scores](docs/check.md).

**Bounded Rust comparison.** The [12 historical differences](#audio-limits-still-open) on ten targets were replayed with `BMZ_PATCH_TUNING=stepped`, 48 kHz, 256-frame blocks and the original preview origins and limits. One onset, nine busy passages and two releases matched exactly: 288,000 stereo frames. This was not a new corpus census or a replay from frame zero. The earlier full-history results below remain historical.

The differences started before the EQ that made them easier to detect. Separate dry and processed comparisons covered Studio oscillators, stereo SFZ playback, filters and a slowly rotating frequency shifter. `tools/check-audio-compat.py` now requires bit equality for these probes. The focused selection passed 27/27 in stepped mode and 12/12 in smooth mode; smooth and stepped are not expected to produce identical pitch motion.

## G7b Desk navigation and upgrades

**Library first.** `bmz desk --library --root DIRECTORY` indexes without opening a score or starting its supervisor. On Linux, a matched installation can automatically replace its own superseded, idle supervisor. A compatible listener stays in place. A separate installation, explicit daemon selection, connected client or job blocks takeover. A pre-handoff server cannot exclude a connection arriving during restart: close other windows and explicitly approve the one-time restart, or cancel. No force-stop is part of automatic opening.

**Native review.** One independent reviewer compared 20 matched views on the public `centrifuge_band` and `decision` fixtures at 800×560 and 1280×800. Real window input covered search and focus return, previous score, playhead-relative section steps, loop bounds, zoomed drag-pan, mute/solo and the active blind comparison clock. On a 32-track, four-bus fixture, wheel and keyboard browsing, collapse and direct reveal reached the last track; the mixer kept Master visible on a later page. A paced silent sink exercised transport, not listening credit or physical recovery.

**Reproduction.** `make test-windows` includes an independently built incompatible listener, pending and busy clients, leases, replacement, matching-build reuse and explicit modes. The one-time path was also exercised against G7a on disposable copies: Esc and Enter cancelled, a late reader blocked confirmation, Retry succeeded after it left, and Play acquired transport without an edit lease. No score source changed. This does not qualify historical DAW sessions or retire the G7a playback gap.

### Fast return to the loop start

`python3 tools/check-engine.py build/bmz` times Play to first consumed audio on the same paused, paced null worker. The two returns use the same loop start without the initial run’s artificial producer stall. Each row is one paired observation, not a latency guarantee.

| Public fixture | Period (frames) | Rebuild | Prepared |
|---|---:|---:|---:|
| Mid-loop entry, 4.5 s loop start | 480 | 79.75 ms | 19.78 ms |
| Same passage | 512 | 85.11 ms | 21.31 ms |
| Start at zero, no chase | 512 | 21.13 ms | 21.28 ms |

After an 84,001-frame partial pass, both mid-loop runs reused all 144,000 frames without DSP. The submitted samples matched independent renders; the worker’s playhead, meter position and block peaks agreed through the next wrap with no starvation, missing frames or underruns. Native Desk reused audio after two wraps and rebuilt after mute. The zero-start pair showed no speedup. Returning from a mid-loop cue to the start still requires a fresh seek until a complete pass is ready. Moving to a third cue or changing the mix or range also requires fresh audio. **This does not speed up an uncovered whole-piece seek.**

## G7a Play, seek and freeze

Same Linux x86-64 machine and [G6c sequence](#playback-under-load), fresh user and cache roots, locked Rust release, 48 kHz paced silent output, 480-frame periods. The production engines used private copies pinned to 53 source and preset files. A now has 51 tracks; H adds a 31-track plug-in score. These are single observations, not hardware latency or a listening test.

**Rust / BMZ, milliseconds** through consumed output. First includes opening and advance preparation. Play two seconds, pause and return to zero, wait 100 ms, replay two seconds, then seek to quarter 64. The mute and restore columns are **BMZ only**, from command to consumption of the changed mix. Rust queue movement alone does not establish that change.

| Score | First | Repeat | Fast seek | BMZ mute / restore | Short frames, Rust / BMZ |
| --- | ---: | ---: | ---: | ---: | ---: |
| A | 1,156 / 1,065 | 18.5 / 19.6 | 255 / 269 | 50 / 50 | 10,432 / 0 |
| B | 454 / 649 | 18.5 / 19.1 | 416 / 511 | 50 / 50 | 18,592 / 0 |
| P | 2,003 / 2,015 | 18.5 / 19.0 | 1,958 / 2,238 | 239 / 240 | 92,768 / 0 |
| H | 5,610 / 4,772 | 20.6 / 17.0 | 1,860 / 4,607 | 120 / 120 | 87,488 / 0 |

**A held seek is still a wait.** BMZ reported no starvation, missing frames or sink underruns in these runs. Post-seek observation covered four seconds on A, B and P, and 36 seconds on H, including a chorus, not the whole piece. H's longest observed gap between advances was 10.82 ms. After pressing Play on an open score, first consumption took 85, 61, 210 and 1,461 ms respectively. Sharing the prepared score removed the second copy on Play: P's first synchronous playback handoff took 6 µs, previously 192 ms. That timing excludes opening the score, preparing the graph and playing it.

- **Fast diagnostics.** A separate inline Play probe on H lost 480 frames with no device underrun. After sharing the live meter and cost path, the same three-second check had no loss and matched both the previous release's PCM and a fresh Fast render. Setup took 1,248 ms, the full 192,000-frame chase through first output took another 3,000 ms, and reserve added 29 ms. First consumption was at 4,290 ms versus 4,542 ms on G6d. This is not the paired Desk run above. On two single-worker, 32-track sampler controls, first output fell from 257 to 78 ms and 280 to 82 ms with identical PCM.
- **Mixer.** A controlled signal at the consumed output went from 0.5 to silence, back to 0.5, down to 0.125594 at −12 dB, then back to 0.5. Each change reached the sink in 48–52 ms. This does not predict response on a graph running near its deadline.
- **Freeze.** Native windows at 800×560 and 1280×800 accepted input during rendering. Changed selection and views, cancelled by button and key, retried, and froze a 137-second strip while transport advanced. The output process stayed in place. Cancelling replacement preserved the previous audio byte for byte. Desk refused to write through a symlink; retry succeeded after removing it.
- **Bounce.** Replaced both executable paths while a relocated Desk was open. It started the original matching worker and played H's exact recording: 12,886,953 stereo frames including release, about 6 min 26 s to render. A fresh process in the relocated full package reused that verified take without rendering. A different source identity correctly kept the older audio separate. Missing, incompatible, symlinked and group-writable replacements at startup were rejected without disabling Live.

## G6d attended cutover

**[Cutover](SURFACE.md#cutover-test) remains open.** Linux x86-64, moved BMZ 0.1.0 headless and full packages, Rust `mz` 0.2 at `89ba8419a160`. Private scores, decisions, plugin states and recordings stayed outside the repository. The automated release rehearsal and the attended checks below are separate evidence.

### Listening, copying and rollback

- A six-file acoustic score ran from the beginning on both engines at 48 kHz, 256-frame blocks, 6,615,278 stereo frames each including a one-second tail. Checked both files and decoded PCM independently. The owner heard a randomized pair of the same 624,303-frame ending, level matched to −21.98 LUFS, and reported **no preference**. This was one passage, not a preference for either engine or a null test. The cross-engine request was marked unverified: the Rust recording was not a BMZ receipt.
- With the source and pre-match renders offline, fresh processes reopened the neutral answer and both sealed recordings. Restoring the Rust project preserved its source hashes and all 73 gate records. Separate installed rehearsals reopened a Rust decision and its media, edited a copy through Sketch and review, and verified rollback.
- Moving the copy to another directory depth exposed a revision change caused by the installation path. Unmodified installed `std/` and `packs/` modules now use the same revision as their built-ins. Two roots × three executables (full, headless, detached) agreed on the eight-file closure and revision. The moved BMZ render matched its prior PCM for every frame. Existing decisions retained their old IDs and original media; they were **not** rebound to the new revision. [Revision boundaries](docs/architecture.md#what-is-durable).

### Bitwig Studio 6.0.11

Imported DAWProject into the actual host, saved in native format, closed, reopened and exported again. Captured stereo digitally via JACK2 at 48 kHz with 1,024-frame blocks, not through speakers. The final three archives and CLAP binary matched the hosted inputs byte for byte.

- **Strict controls.** Bitwig had ignored a post-fader return and clamped the pitch wheel. Return buses now export as effects; pitch uses the host's centered wheel and the resolved ranges. Eight- and sixteen-note checks covered center, both directions, a −12 dB return (0.251189 linear) and a bus with both a direct feed and a send. Pitch error was at most 0.18 Hz. Each native reopen matched 210,000 onset-aligned stereo frames including releases. A send to master is reported as lossy and rejected in strict mode.
- **Migrated session.** Eleven BMZ instrument/effect instances reopened with routes, five notes, filter automation (1,800 → 400 → 1,200 Hz), a 120 BPM 4/4 → 96 BPM 2/4 change and two muted references. Muting all produced silence. Played each editable lead and reference separately; each reference matched its embedded 192,000 frames. Strict refusal preserved the prior destination. Permissive export dropped sidechain and keyswitch information and approximated controller values and automation smoothing.
- **Not lossless.** The automated native reopen differed over the first 1,039 frames (about 22 ms, peak absolute difference 0.04941); current Rust also differed at onset. Bitwig's subsequent DAWProject export mislabeled instrument roles as audio effects despite working native playback. Two older archives with MZDS v1 states did not sound, even with their original IDs. The current Rust reader accepts v2, not v1. Keep these archives and the environment that created them; no v1 conversion was established.

### Devices and remaining checks

- Two Pianoteq 9.2.4 VST3 and three OrbitCab 2.5.0 CLAP instances on an isolated one-bar rig produced identical nonzero stereo cold, warm and after state rebind. After one canonical save, subsequent states were stable. An offline SoulX-Singer CPU phrase required explicit local configuration after migration; cold store and reuse produced 96,000 frames without fallback.
- A silent stream reached the USB output through PipeWire. Removing just that stream released two held gates; recovery stayed paused until explicit Play at the retained frame. A software ALSA sequencer source exercised overlapping notes, sustain, panic, disappearance and explicit reconnect. **Still required:** a physical controller, actual interface interruption and audible recovery. The owner deferred that session. Neither a software port nor a silent stream closes it.

Repeat the automated portion with `make dist`, `python3 tools/check-dist.py`, `python3 tools/check-dist.py --headless-only --isolated` and `python3 tools/check-cutover.py --reference /path/to/mz`. Run `make -C pkg/clap qualify` for callback and signal comparisons. These commands do not substitute for a DAW, hardware or human listening.

## G6c production rehearsal

Runtime through `61f04f0f4d`; release checks and refreshed build identities at `a08fe8bd07`. Linux x86-64, Threadripper 3990X, 128 logical CPUs. The reference was a fresh offline, locked release of Rust mz, not the older installed binary. Both engines passed the same 112 static gates on two native scores (A: 47 tracks, B: 20) and a sample/plug-in score (P: 22). The 37 source files were pinned in private copies; later edits in the live library were not mixed into the comparison. No new assets, private scores or recordings are distributed.

### Playback under load

Private drivers used the production engines, fresh user/cache roots, 48 kHz paced silent output and 480-frame periods. **First** includes opening the score and any advance preparation through first consumption, not just time after pressing Play. After two seconds: pause, return to zero, wait 100 ms, play two seconds, then Fast seek to quarter 64. Timings are individual observations in ms, Rust / BMZ, not guarantees or physical-device latency. The long-seek measurements include the pre-roll and WAV improvements at `41a9031829`, before the final snapshot optimization.

| Score | First | Repeat | Seek to resumed consumption | Short frames reported |
| --- | ---: | ---: | ---: | ---: |
| A | 1,461 / 1,126 | 18.6 / 17.2 | 268 / 356 | 11,424 / 0 |
| B | 490 / 683 | 18.5 / 20.0 | 394 / 493 | 17,184 / 0 |
| P | 2,119 / 4,498 | 20.6 / 19.1 | 2,162 / 17,249 | 102,336 / 0 |

**Held output is not seamless playback.** BMZ waited for the new graph and its reserve. It reported neither a dry producer nor a sink shortage during those runs. Rust's short-frame counts are not additional elapsed time. P also took 3,531 ms to confirm mute and 1,588 ms to restore it in the slow run. In an earlier run P sought in 3,036 ms and confirmed both changes in 260 ms. Heavy system contention was observed around the outlier, not controlled or proven causal. Do not treat that pair as an isolated regression or discard it. A and B confirmed mute/restore in 50–60 ms. Rust's queue advancing past a command is **not** proof of the changed mix.

**Controlled shorter comparison on P.** Same start and repeat sequence with 300 ms of play each, seek to frame 65,455, then mute and restore. CPU pressure during these runs was 0.3% / 0.2%, memory pressure 0% / 0%. First consumption: 2,326 / 2,261 ms; repeat: 18.6 / 18.7 ms; seek: 721 / 923 ms; short frames: 33,056 / 0. BMZ spent 86 ms on setup and 814 ms producing audio including chase, with 60 ms of lead. Confirmed changes took 260 / 270 ms **in BMZ**. This is not a repeat of the long seek.

The first playback snapshot still runs synchronously. Bounded parallel copies cut this hold from 1,009 to 192 ms on P and open-through-first from 4,008 to 2,261 ms. On ten independent sample banks the hold fell from 116–124 to 22 ms with comparable peak RSS (562 vs 558 MiB); the single-worker path stayed serial. First, repeat and post-seek frame and level witnesses agreed. Cancelling preparation in Desk left it stopped; explicit Play then advanced normally.

**Native windows, separate from worker timing.** On Xvfb at 1040×680, sampled the changing Arrange area for three seconds during playback, then pressed the first Mix strip's mute twice. The 95th-percentile visible update gaps on A and P were 33 / 29 ms and 109 / 33 ms respectively (Rust / BMZ). First mute highlight took 159 / 73 ms and 144 / 80 ms. These are screen readbacks, not audio acknowledgements. The 48-track, 98,304-event study passed offscreen GPU geometry and readback, reached track 48 event 2,048 after zoom and pan, and kept it visible at 800×560. A normal window failed explicitly without a display.

### Sound, capture and recovery

- **Hosted devices.** CLAP, MIDI-only and VST3 event probes matched current Rust on order, timing, switches, bend, pressure, legato and chase. Mixed meter, stepped automation, live override, restore and latency changes have separate checks. Two instances of one class kept 0.25 and 0.75 independently in each format. Both sounded together, survived editor restoration, and printed to a private take. Writing and explicitly binding both presets reproduced reference PCM; swapping them did not. No automatic score edits. Six installed CLAP/VST3 modules each printed 96,000 non-silent frames; this is not vendor-wide certification.
- **Voices.** An installed offline SoulX-Singer on CPU stored one aligned phrase in 31.85 s, reused it in 1.97 s and exported 96,000 frames without fallback. Separate checks covered legacy and v3 requests, prompt/profile and model identity, interrupted batches, cache corruption, disabled storage and explicit mixed fallback. No claims about other models or GPUs.
- **Record and export.** A whole-piece take of A contained 8,928,416 stereo frames (186.009 s including release). Reopening and playing the pinned take preserved its original receipt. A fresh 32-bit float WAV matched the full PCM SHA-256; file and receipt hashes were checked independently. After an engine identity change, Desk flagged the older mix and still played the original bytes. A cold miss and warm hit both matched the first 96,000 frames. The [300/301-second cases](#playback-and-capture) remain separate.
- **Interchange is lossy.** Parsed all 48 MIDI tracks (15,800 events) and checked the DAWProject ZIP and XML (55 tracks, 5,495 notes). Both reported two unbound parts. MIDI additionally dropped five expression mappings and approximated shared channels, pitch, velocity and tempo (41 approximations). DAWProject dropped one expression mapping and approximated automation smoothing, glide and the tempo ramp (nine approximations). These were permissive exports, not strict or DAW reopens.
- **Failures.** Independently lost the sink, a live host and the graph task with a dirty roll in the affected window. Reset where required did not auto-play. After explicit Play, staging still produced MIDI 63 over the unchanged MIDI 62 source. The graph test interrupted a real producer before its terminal result in a private build; this is not containment of a whole-process crash. Killed bounce, comparison and Lab jobs separately, checked cancellation, explicit retry, publication and draft retention. A null sink never earned listening credit.

### Release and handoff

Both Linux archives ran after relocation. Headless native commands also ran in a private Bubblewrap root with the extracted product, work directory and loader dependencies, without Rust, the checkout, window libraries or sound servers. The full profile used a private display. Moved a controlled Rust request, answer, two different recordings and their receipts; reopened with the original offline, checked hashes, then restored the original and reopened it with Rust. Matching bytes remain **unverified listening evidence**. No live project was migrated.

The scoped Blood cohorts passed 422 and 341 tests; the final projection rerun passed 369 affected tests, not 369 additional cases. All 11 public pieces plus the decision example passed acoustic checks. The DSP ring delivered 24,000 frames with zero deadline misses or missing frames; an injected 17-frame shortage was counted and zero-filled. The native CLAP host exercised two concurrent instances and a 1,029-event burst without callback allocations, frees or locks. The product chain matched through the tail at 44.1 and 48 kHz with aligned and irregular blocks.

Repeat with `make test-dsp test-clap test-examples test-physical test-windows test-dist`, `python3 tools/check-dist.py --headless-only --isolated` and `python3 tools/check-cutover.py --reference /path/to/current/mz`. Also run `tools/check-{output,monitor,engine,external,host,devices,vocals,resources,record,migration,midi-events,interchange,decision,daemon}.py` with `build/bmz` (`build/bmz-output` for output), `--desk` for host/devices and `--reference /path/to/current/mz` for migration/MIDI. Private performance measurements require the same scores, assets and observation intervals; the fixtures do not reproduce those timings.

## G6b daily Desk

Candidate `73676b8a6f` including `422244877a`, `33ea7291cb` and `b0ad925cdb`. This is a workflow check, not a new Rust corpus comparison. See the [Desk walkthrough](PROPOSAL.md) for the controls.

### Playback and capture

| Whole selection at 48 kHz | Bounce frames | Late Fast and Exact playback |
| --- | ---: | --- |
| 300 s | 14,400,000 | Final marker, then Finished |
| 300 s + 31 ms release | 14,401,488 | Final marker and release, then Finished |
| 301 s | 14,448,000 | Final marker, then Finished |
| 301 s + 31 ms release | 14,449,488 | Final marker and release, then Finished |

Each full Bounce matched fresh master PCM byte for byte. The four native windows started playback and sought late; they did **not** run uninterrupted for five minutes. A half-second end loop repeated. The isolated engine check consumed and reused all 12,000 or 13,488 requested frames from the late cue, with first signal at frame 3,001. Two graphical Exact runs (300 s without release and 301 s with release) each reported **480 missing frames** on the paced silent sink. These are not dropout-free or physical-device results. The whole selection including release is bounded at 600 s: exactly 600 passed, 600.001 and 601 were refused even with a late cue.

- **Play take** keeps the chosen recording across edits, seek, pause, replay and output recovery. A remained audible in the rendered signal while the new mix was muted; explicit Update produced silent B without altering A. Switching between compatible targets during playback carried the current loop and cue. Unrelated or incompatible targets started paused. Returning restored the original draft. No gapless-switch claim.
- **Lab** compared saved MIDI 62 with staged 63. Freeze and Record kept the saved pitch with live mix controls, not the staged edit. Separate reopens checked degree-relative edits, velocity and held notes. Gate-only entries can ring but cannot be trimmed. Resetting a failed output retained a draft and left playback stopped until Play.
- **Keys** and the score share the master limiter in Fast playback on an eligible static, centered, unity-gain master with a single limiter. Tests include held input, release and gain transitions. Other master graphs and Exact still combine processed audition with playback; this does not establish shared processing for arbitrary plug-ins.
- **Review** loaded both sides of a 301-second comparison. The paired listening copies exceeded the 64 MiB transaction limit individually. Retry returned the same request; altered audio was rejected. A crash before publication can leave unreferenced complete copies. A blind trial can switch while paused. Revealing X is neither a vote nor proof of listening. Silent output earned no credit.

### Native interactions and repeatable checks

Rendered 20 scenes each at 800×560 and 1240×820, with 11 baseline views per size and no change to the score or review store. `sketch-keys` shows simultaneous editing and held keys; `review-abx` uses a reproducible revealed example, not the live random choice. Native input covered grouping and scrolling, stacked curves, pointer release, ruler zoom, selective capture and undo, focused text, patch port and source return, vocal fallback navigation, blind trials and visible output recovery. Clicking a meter pinned a frame across three concurrent tones; forward and reverse source-line navigation returned to the same owner without moving it.

`make studio` and 486 tests passed across `journal`, `waves`, `relay`, `output`, `fx`, `sound`, `keys`, `sketch`, `session`, `bmz` and `desk`; two DSP package tests, ABI and CLAP host checks passed separately. Integration checks: `tools/check-{engine,monitor,output,windows,review,decision,journal,evidence,changes,daemon,record,writing,devices,vocals,kernels,docs}.py`. Use `build/bmz-output` for the output check and `build/bmz` for the others. See [G6c](#g6c-production-rehearsal) for subsequent production checks and [order of work](#order-of-work) for the remaining handoff.

## G6a.1 repair qualification

Candidate `8b90e137ef`, including the transfer and oracle milestones. Same Rust reference as [G6a](#compatibility-measurements). The original 2,967 inputs remained unchanged. The expanded census adds 28 files and four directory opens: **2,999 targets**, not distinct pieces. This includes hidden history. Of the additions, 24 were comparable and eight were rejected by Rust. The comparisons used read-only source and existing pack mounts, not newly installed assets.

### What changed

- **Exact playback and export.** The old clipped-ramp collision no longer reuses another revision’s PCM. The regressions cover both edit orders, unchanged hits, full and cropped prints, stems, sample-rate and block boundaries, and sibling pads that change how a kit is rendered. A cache claim is not a listening proof: receipts distinguish unverified cache history from checked audio.
- **Review and publication.** A member, its spine and the directory resolve shared control impact against the project. Membership, import priority, aliases and consulted providers are guarded through publication and recovery. A section receipt covers that occurrence, not every effect of the edit. Use a full render or explicitly grant wider consent in [Apply](docs/check.md) or [Desk](docs/desk.md). Not even wider consent covers a pinned edit reviewed in the wrong occurrence.
- **Checks and exchange.** Unbound sampler targets and excessive generated vocal releases fail in `check`, `eval` and Desk Health. Live skipped rows remain visible but no longer make a saved baseline unreadable by Rust. The mixed, plain and silent baseline fixtures worked in both reader/writer directions. Strict state export checks inner format and class; resource reports distinguish access from playback. Migration retains WAV/receipt pairs without granting approval. A migrated decision was compared, applied, reopened and reprinted; Rust still read the unchanged original.
- **Scores and routing.** All 18 previously rejected opens now compile. Sixteen reduced cases were accepted by both engines. Coverage includes quoted multiline lyrics, section-specific voice modes, recursion, derived and reused parts, mixed patch arguments, SFZ, bus-input targeting, sends and kit levels. An aliased external helper can supply music without making its unused parts local routing mistakes. A bare import still warns.

### Event and file comparisons

**Smooth remains the default.** Use `BMZ_PATCH_TUNING=stepped` for the historical patch-tuning schedule, consistently across playback, rendering and review. See [patch performance](docs/lang.md). The schedule and PCM results below use stepped tuning, not the default.

| Comparison | Matched opens | Different | Rust rejected | Assets unavailable |
|---|---:|---:|---:|---:|
| Static outcomes and diagnostic codes | 2,092 | 0 | 148 | 759 |
| Performed music and expression projections | 2,851 | 0 | 148 | 0 |
| Full schedule, 48 kHz / 256 | 2,851 | 0 | 148 | 0 |
| Chased `[150001, 250123)`, 44.1 kHz / 127 | 2,851 | 0 | 148 | 0 |
| Exported MIDI, entire file byte-for-byte | 2,851 | 0 | 148 | 0 |

The full static run had two extra-warning targets. After the project-scope fix, targeted replays passed all 20 old failures (18 opens and two warning cases) and all 24 comparable additions. The table combines that replay with the unaffected results. Asset skips are not passes. The diagnostic-only change did not require repeating the audio census.

The schedule comparisons cover 23,745,736 full and 322,495 chased events. MIDI includes 8,046,243 channel messages and 2,511,980 attacks; the conductor titles now agree too. Separately, all 64 scheduler probes and the hosted CLAP, MIDI-only and VST3 event checks passed. Matching dispatch is not a comparison of third-party audio.

### Audio limits still open

**104/104 public stereo probes passed**, including an exported tail after a final note-off at form end. The three real-input passes each considered 2,953 opens after omitting 46 single-source directories. Each excluded 148 Rust rejects, 918 without a renderable part or form, 665 external-device cases and 75 missing assets. Voice comparisons used the built-in singer.

| Window | Bit equal | Within limits, not bit equal | Different | Silent | No relevant event |
|---|---:|---:|---:|---:|---:|
| Onset | 904 | 241 | 1 | 1 | 0 |
| Busy | 875 | 261 | 9 | 1 | 1 |
| Release | 874 | 270 | 2 | 0 | 1 |

**3,425 of 3,437 signal-bearing comparisons passed.** The remaining 12 are the same windows on ten targets as in the earlier stepped diagnostic. Replaying each from frame zero while keeping its absolute interval fixed did not clear any. The longest release needed a separate run with a longer timeout. No alignment, normalization or tolerance changes.

| History | Over RMS limit | Over peak limit | Over envelope limit | Worst channel RMS error | Worst peak error |
|---|---:|---:|---:|---:|---:|
| Original previews | 12 | 4 | 2 | 1.578e−5 | 7.224e−5 |
| Exact from zero | 12 | 6 | 2 | 1.832e−5 | 6.843e−5 |

Counts overlap. Onset and release edges agreed to the frame. As a separate diagnostic, temporary read-only overlays replaced EQ with unity gain in both engines for 11 previews, and with neutral EQ preserving device addresses for the last mixed release. All 12 controls passed (worst RMS 1.37e−7, peak 9.54e−7). This localizes sensitivity to the EQ path; it does **not** identify the first divergent operation, fix the mixes or establish audibility. The real windows remain failures. Reproduce an exact replay using `tools/check-corpus-audio.py --only-from REPORT --exact` with the original pass and tuning policy.

**Next:** [G6b daily-driver Desk](#order-of-work), then production load and attended cutover. The direct-kernel S2 expression-range question, external singer and device fidelity, DAW reopen, hardware recovery and human listening are not certified here.

---

**Historical G6a audit · before repairs**

## Reproduced blockers

These are small experiments, not extrapolations from source review. All writes, including successful `apply`, were to disposable projects.

### Exact output can reuse stale PCM (R2, R5, R6)

On stock BMZ, start with an empty cache and this one-beat `spine.mz`:

```text
piece receipt
meter 1/4
tempo 120bpm
form a:1
tail 0s
part line in a : Poly = stack(note(C4, 0.09375beats, gate = 1.0).express({volume: [[0,0],[0.75,0.75]]}), note(D4, 1beats).at(0.046875beats))
track air = line -> synth.woodwind() -> master
```

Run `bmz render spine.mz --no-daemon --sample-rate 48000 --receipt --json -o a.wav`. Change only `[0.75,0.75]` to `[1.00,1.00]`. Render again to `b.wav`, then to `fresh.wav` with `--fresh`. Use fresh destinations throughout.

- **Observed:** the source digest changed; the full `pcm_checkpoint` key and `realization_sha256` did not. The 24,000-frame hit for B returned A’s PCM. Fresh B matched a separate cold B, not warm B. Reversing the edit reproduced it. An unchanged repeat correctly hit; `[1.00,0.80]` correctly missed and matched fresh output. After `--fresh`, the next B hit returned B.
- **Magnitude:** 1,870 stereo frames differed, peak error 5.78e−7, below the corpus tolerance. This violates exact cache identity, not a demonstrated audible difference. The receipts said reviewable. No claim that a stale take passed independent apply, reached a user’s speakers or affected the measured corpus.
- **Discriminator:** the one-slot woodwind cuts off a volume ramp after 1,125 frames. `eval --events` shows the first target move from 0.4998519123 to 0.5. Both continuous curves reach 0.5 at takeover. `pkg/perform/control.blood:192` retains endpoint information and `pkg/perform/control.blood:315` rounds before interpolation, while `pkg/session/cache_identity.blood:77` records the pre-rounding clipped value and duration. Test the effective scheduled stream, not just the stored curve.

### Consent, checks and transfer

1. **Shared impact is undercounted (C2/C4).** Make a spine with `bus air = [fx.gain(-3dB)] -> master` and two member files, each with a distinct part and one track feeding `air`. Stage `air.gain / gain_db` from −3 to −2 with `--local`. Staging against the directory refuses (exit 4), names both inputs and asks for `--acknowledge-bus air`. Staging against one member or the spine directly reports no shared bus, produces a reviewable render, and `apply --as-reviewed` succeeds. The shared declaration changed and both tracks still routed through it on directory reopen. This is a consent gap, not an unrelated file write or an observed publication race. No second track’s PCM was measured in that experiment. A member open guards sibling bytes during publication but does not compile their routes. Compare Rust `crates/muz-workspace/src/store.rs:1213` with BMZ `pkg/book/load.blood:170`, `pkg/session/changes.blood:196` and `pkg/session/change_history.blood:120`.
2. **False success in `check` (R7).** In Rust `crates/muz-gates/tests/X_perform_repairs.rs:12`, both measure 2 s and pass `prosody(max_phrase = 2.5s)` with `gate(100%)`. Add `releases(0, 0.5, 2s)` as at line 40: Rust measures 8 s, fails the phrase and syllable-coda checks and exits 1; BMZ reports 2 s and exits 0. Separately, on `form a:1`, `track t = synth.studio() -> master` and `check t: overrun, zone_coverage`, Rust fails the unresolved target (1), BMZ emits two Unverified rows (0). A **bound** nonsampler correctly gives Unverified/0 in both. On both failure cases `eval` exits 0 in both but BMZ’s `failing_checks` is empty while Rust lists the failures. See Rust `crates/muz-gates/src/prosody.rs:154`, `crates/muz-gates/src/lib.rs:519` and BMZ `pkg/perform/voices.blood:139`, `pkg/gate/score.blood:258`, `pkg/gate/inspect.blood:50`.
3. **Strict export can preserve an incompatible inner preset (X1/X4).** Use `clap("org.example.voice", state = "voice.raw", p7 = 0.25)` and `dawproject --strict`. Both accept opaque bytes; both refuse a top-level CLAP preset for `other` with exit 1 and no output. Put the latter in a JSON envelope with `format` set to `mz-plugin-state`, `state_base64` containing the complete preset, no outer ID. Rust refuses as `device.external_state_container`, **not** an inner-ID diagnosis. BMZ exits 0 with `passes_strict=true` and adds a new header around the intact mismatched preset. Rust also refuses an MZV3 payload; BMZ wraps it as CLAP. This is archive inspection, not DAW behavior. Declare the state in the score for comparison: the Rust alias-only control did not embed the configured default. See `crates/muz-interchange/src/dawproject.rs:719`, `pkg/plugs/state.blood:220`, `pkg/session/daw_device_external.blood:66`.
4. **Rollback can fail to consume a new baseline (R9).** Save a baseline with `check --save-baseline` on the `MIX` fixture in `tools/check-acoustic.py:157`. BMZ emits three extra `Skipped` rows. Rust reading it with `--baseline` exits 1, reports unknown variant `Skipped` and returns current rows without deltas. BMZ reads the Rust baseline (0). Both directions and same-engine controls succeed on the plain and silent `SHORT` fixtures. This is directional, not a claim that every baseline is incompatible. See `crates/muz-cli/src/cli_check.rs:385`, `pkg/gate/report.blood:190`.
5. **File verification has limits (O3/R10).** Render a Rust WAV with `--receipt`, then plan and migrate into a new directory. Plan correctly labels `take.wav.receipt.json` unclassified/not selected. Migration reports `verified=true`, copies the score and WAV byte-for-byte but not that receipt. Original files stayed intact. Separately, an unprivileged `check --inventory` on a zero-byte mode-000 `.clap` labeled the binary readable, the row verified and playback unverified. No plug-in was launched. See `pkg/session/migrate_inventory.blood:80`, `pkg/plugs/config.blood:141`, `pkg/session/inventory_external.blood:35`.

### What a review proves

- **Documented section policy (C4), not a forged proof.** Two one-beat sections; the track sounds only in B. Stage −12 → −9 dB, render the change for A with `--receipt`, then `apply --as-reviewed`. A’s before/after PCM hashes agreed. CLI apply exited 0; B’s PCM changed. The receipt accurately identifies A (`PROPOSAL.md:235`, `pkg/session/change_batch.blood:166`). It need not cover an audible effect of the edit. Make wider impact explicit without losing useful sectional reviews. Desk rejects silent comparison material (`pkg/session/review_audio.blood:106`); its Both indicator requires consumed signal on each side, not complete playback or evidence of hearing the changed event (`pkg/session/desk.blood:375`).
- **Reported option vs verified signal (R6).** In the nonvocal full native case from `tools/check-evidence.py:299`, changing just `pcm_sha256` to zeros refused with exit 4 and left the source alone. Changing only `cache.fresh_vocals` from false to true passed and applied. `pkg/session/render.blood:174` compares independently rendered audio but does not attest this requested option. No false hit or altered audio was shown by **this** probe. It is separate from the actual PCM-reuse bug above.

## Compatibility measurements

**Reference:** Rust mz 0.2.0 `89ba8419a1606e03a5d51a76aae451c26c7d04a9`, newer than the matrix’s original pin. Offline locked release CLI without default features; Desk contracts compared to Rust source, not a side-by-side Rust window. **Candidate:** BMZ 0.1.0 `f3b7f0f787394f2e82e0a7c16b4da86553df3ca1`; CLI SHA-256 `35724f65379422f480b4943acd672da57987ba4cacce23d6a9ec709eb1bcfd4b`. Linux x86-64. Separate diagnostic builds are not counted as shipped results.

The local census had **2,967 targets**: 2,578 source files and 389 directory opens including hidden history. A directory and its members, and different revisions, may represent the same music. These are not 2,967 distinct pieces or statistically independent trials. Read-only project mounts, isolated settings and scratch outputs; no asset installation. Discovery and size/mtime fingerprints were unchanged, as was a content fingerprint over 633 Rust source, manifest, lock, std and pack inputs. No path, project digest, user score, recording or private output is needed in this report.

### Compilation, event scheduling and MIDI

Each row accounts for all 2,967 opens. **Different** means both yielded comparable data; **BMZ rejected** is separate. Skips are neither passes nor failures. Counts across rows overlap.

| Comparison | Match | Different | BMZ rejected | Rust rejected | Assets unavailable |
|---|---:|---:|---:|---:|---:|
| Static verdicts and diagnostics | 2,048 | 2 | 18 | 140 | 759 |
| Written / performed projection | 2,782 | 27 | 18 | 140 | 0 |
| Full schedule · 48 kHz / 256 | 2,437 | 372 | 18 | 140 | 0 |
| Chased schedule · 44.1 kHz / 127 | 2,685 | 124 | 18 | 140 | 0 |
| Exported SMF, complete event stream | 2,480 | 329 | 18 | 140 | 0 |

- **Compilation.** The same 18 failing opens across all five comparisons (five distinct implicated source contents) hit E0102 at ordinary quoted multiline lyrics. Minimal case: `meter 2/4`, `form a:1`, `part singer in a : Vocal(voice = "alto", mode = Melody)` with `score { | c4:q c4:q | }`, then `lyrics "la` and ` la"` on the next physical line. Rust accepts; BMZ exits 3. Joined, escaped newline and triple-quoted controls compiled in both. This conflicts with `docs/lang.md:27`; investigate declaration-to-body parsing, not just tokenization (`pkg/syntax/declarations.blood:126`, `pkg/score/src/compose.blood:176`). The other two static differences were eight extra W0312 routing warnings, not eight more bad scores. On reference-unavailable inputs the static checker still considers rejection, asset-status loss and failing gates, but does not require every warning to match (`tools/check-projects.py:163`).
- **Other isolated Rust-valid rejections.** Positional `Vocal("alto")` (E0108), one singer switching Melody/Rap by section (E0366), recursive `count(100)` in a score assertion (E0357), `node o = osc.sine(note.freq)` then `filter.svf_lp(input = o, 2kHz)` (E0233), and `automate band.in.gain_db: 0dB -> -12dB` on a processed bus (E0305). All-positional filter and `band.out` controls succeed in both. In Rust `crates/muz-score/tests/W_query_repairs.rs:29`, `transpose("lead", 12st)`, a string binding and a later same-part use compile. All three cold opens fail E0321 in BMZ; using the actual pattern as the first argument succeeds in both (`pkg/muse/pattern.blood:134`). Warm edit invalidation is separate. These probes are not additional corpus counts. Rust `crates/muz-sema/tests/S_patch.rs:189` and `crates/muz-score/src/topology.rs:648`; BMZ `pkg/patch/src/ports.blood:6`, `pkg/wire/targets.blood:44`.
- **Projection.** All 27 differences involve vocal and expression metadata. 14,705 differences in each of five overlapping fields (written vocal; generic and track vocal/expression), not five sets of missing notes. On a small `vibrato(5Hz, 25c, 70ms)` probe the BMZ tone exposed rate, depth and delay plus `{}` expression where Rust emitted nulls. The null vs empty shape describes the probe, not necessarily every field in the corpus. The generic projection is not a target-specific renderer. This does not show missing audible vibrato. See `pkg/session/inspect_music.blood:25` and Rust `crates/muz-cli/src/eval_json.rs:469`.
- **Schedule.** Compared ordered pre-host event streams by device path, not silent-node topology or realized plug-in state. Checked events including identity, absolute frames, block offsets, kind and typed payload/f32 bits. Chased range `[150001, 250123)` in frames. On the 2,809 jointly decoded reports, full totals were **23,279,026 Rust vs 22,014,488 BMZ**, chased **319,355 vs 314,013**. Counts include disagreements, not matched events. Only the aggregate counts of voice-expression steps and ramps differed; a changed event shifts subsequent positional comparisons. The 64 fixed cross-engine schedule probes passed. The project results below explain why that alone was insufficient.
- **MIDI.** `dawproject` to `.mid` from saved source, not hosted device capture. 2,480 files byte-identical. Decoded every other successful pair through end-of-track: all 329 differ only in the conductor’s `FF 03` title. In 282 cases BMZ appends `.mz`; the other 47 also differ only in that single field. With no piece title, passing `spine.mz` gave Rust `spine` vs BMZ `spine.mz`; passing its named directory gave Rust the directory name vs BMZ `spine.mz`. An explicit title matched. **All 7,980,747 channel messages** including 2,490,056 nonzero note-ons agreed by track ordinal, absolute tick, order, status and payload. 8,026,483 events per side including metadata. The 11 shared public examples also matched byte-for-byte (9,537 events, separate population). This does not imply that internal schedules, DAW import or audio agree.

### Native sound

103/103 synthetic cases passed across their checked stereo taps. On real inputs the checker omits 46 single-source directory opens, leaving **2,921** per pass. Each pass excluded 140 Rust rejects, 902 with no renderable part/form, 665 using external devices and 75 missing assets. That leaves 1,139 per pass before the further exclusions shown. Built-in voices only; no nondeterministic hosted PCM comparisons. No timeouts in these completed runs.

| Stock pass | Bit equal | Within limits, not bit equal | Different | BMZ reject | Silent | No relevant event |
|---|---:|---:|---:|---:|---:|---:|
| Onset | 723 | 211 | 186 | 18 | 1 | 0 |
| Busy | 661 | 235 | 223 | 18 | 1 | 1 |
| Release | 730 | 252 | 138 | 18 | 0 | 1 |

At 48 kHz / 256, start with 24,000 frames. Onset uses the prefix, extends a quiet pair from zero through a later attack when affordable, otherwise previews (224 exact extensions, 277 previews). Onset differences split into 45 prefix, 60 exact extensions and 81 previews. Busy selects by attack density. Release includes **up to** 9,000 frames after the last scheduled off, possibly zero: the exclusive form end clips the window and no export tail is included (`tools/reference-audio.rs:259`). Of the signal-bearing comparisons, 1,113/1,119 busy and 1,120/1,120 release were previews, including every difference on these two passes. No time alignment, normalization or perceptual equivalence claim. On active channels: threshold 1e−5, edges within one frame, peak error ≤2e−5, RMS ≤2e−6, envelope ≤1e−5, spectral error ≤0.001 and correlation ≥0.999999 where defined. Paired inactive channels skip residual metrics; two such channels mean no signal. Bit equality checks both complete channels (`tools/check-corpus-audio.py:81`).

### Why pitch curves matter

A one-beat A4 at 120 BPM, `gate = 1.0`, `.express({tuning: [[0, 0], [1, 2]]})`, feeds `osc.sine(note.freq * exp2(note.expr(3) / 12.0)) * 0.25 * note.gate` in a stereo patch. In `[0,24000)` Rust emits 34 steps; BMZ emits a step and a ramp. Peak error 0.4731, RMS 0.2130, correlation 0.2740. BMZ JIT and interpreter agreed bitwise. Constant tuning or ignoring the lane removed the PCM difference. This is a reproducible policy difference, not a listening judgment or a demonstrated JIT defect.

Rust samples at roughly 15 ms intervals bounded to 2–64 subdivisions (`crates/muz-perform/src/gestures.rs:445`, `crates/muz-render/src/prepare.rs:574`). BMZ deliberately smooths patch tuning (`docs/lang.md:134`, `pkg/perform/control.blood:299`). In an isolated rebuild only the patch-tuning projection was changed to use steps. Same settings, reference, selection and windows, **only stock failures** replayed. Each replay also reproduced the 18 rejects; those are excluded from this table.

| Diagnostic replay | Stock differences | Now match | Residual |
|---|---:|---:|---:|
| Full schedule | 372 | 372 | 0 |
| Chased schedule | 124 | 124 | 0 |
| Onset PCM | 186 | 185 | 1 |
| Busy PCM | 223 | 214 | 9 |
| Release PCM | 138 | 136 | 2 |

535 of 547 discrepant PCM comparisons recovered (485 bit-identical, 50 within limits). The 12 residuals span 10 targets: one sampler onset, five sampler and four mixed busy, one sampler and one mixed release. All residuals were previews. Across all passes 286 targets had a stock PCM difference. Do not infer that all remaining differences are sampler bugs, or that the diagnostic would preserve every original match. **Keep the smoother behavior distinct from a promise of Rust output.** Decide how old scores select semantics, then rerun the entire matrix, including originally passing cases and exact-from-zero controls for residuals.

## Inventory and execution evidence

**Commands and language.** Cross-checked headless help and the Rust Desk parser (`crates/muz-cli/src/cli_desk.rs:12`) against BMZ help and dispatch. All 18 public families, ten nested actions (devices list/inspect/state, changes list/rebase/discard, daemon status/stop/restart, import midi), 87 headless long-option placements plus seven Desk options and six `-o` placements have counterparts. Counts exclude help/version; presence is not option-combination or exit-code parity. BMZ adds measure, migrate, trace, changes preview, daemon serve/cancel. All 24 names for nine docs topics resolved even uppercased with surrounding spaces; unknown exited 2 in both.

The current Rust `crates/muz-score/src/eval/signatures.rs` registry has 125 free names and 24 pattern, four curve, two device and nine string methods. All 164 entries have counterparts. Compared normalized argument signatures, including the grouped vs flattened strum aliases; also checked 12 pattern function forms and ten constructor entries, not 22 additional unique names. BMZ adds `str.chars` and `str.parse_num`. The 53 Rust patch call spellings correspond to 52 operator spellings plus statement-level oversampling (`pkg/patch/src/ops.blood:30`, `pkg/patch/src/lists.blood:168`). This census cannot establish overload semantics. Shared public sources: 17 std + six packs + 14 example files identical; 183,321 tokens per engine matched and formatted bytes agreed for all 37, with clean follow-up `fmt --check` on copies.

**Patch inventory.** Rust `crates/muz-sema/src/patch.rs:1430` defines the enumerable signatures. The following are the common spellings, including aliases; `oversample` is the one statement in BMZ, not a missing operation.

`abs`, `bow_junction`, `clamp`, `clip`, `cos`, `db_of`, `db_to_lin`, `delay.read`, `delay.write`, `detune`, `env.adsr`, `env.mseg`, `exp`, `exp2`, `filter.allpass1`, `filter.notch`, `filter.one_pole_hp`, `filter.one_pole_lp`, `filter.svf_bp`, `filter.svf_hp`, `filter.svf_lp`, `gain_of`, `hold`, `hz_to_midi`, `keys_held`, `lfo.sync`, `lin_to_db`, `ln`, `log`, `log2`, `max`, `midi_to_hz`, `min`, `noise.white`, `note.expr`, `osc`, `osc.saw`, `osc.sine`, `osc.square`, `osc.tri`, `osc.triangle`, `oversample`, `pow`, `recip`, `resonator`, `shape`, `sin`, `slew`, `sqrt`, `tanh`, `waveguide.string`, `wavetable`, `zone_reader`.

### Reports and process contracts

The usual classes are 0 success (including warnings), 1 failed gate / noncanonical format check / strict refusal, 2 usage, 3 compile, 4 runtime or I/O. The status of a valid JSON document still matters. In a paired closed-reader probe, `tokens` and `eval --json` kept 0 and a failing `check --json` kept 1 without a broken-pipe diagnostic in either CLI. BMZ’s writing check covers invalid flags, unknown targets and missing files (`tools/check-writing.py:569`); this is not full error-code, multi-diagnostic or stderr parity. See changed consumers below.

On BMZ, the gate report remains an array on failure. The saved baseline carries piece identity and metrics; silent telemetry uses strings `-inf` and `NaN`, not invalid JSON floats (`tools/check-acoustic.py:165`, `tools/check-acoustic.py:283`). An unwrapped mismatched preset still returned a strict refusal report without publishing a destination. Profiled exports bypass review. These are checks of specific consumers, not every nonfinite path or producer/reader pairing.

### Installation and isolation

This is the current **BMZ lookup contract**, from source plus selected fixtures, not an assertion that all precedence permutations ran. A built-in `vocals --warm --fresh` probe with only the legacy cache override created a BMZ subtree there. With both overrides present it wrote under the BMZ root instead. The old sentinel file remained intact. `XDG` means the appropriate config, data or cache root, with home defaults. Do not use a legacy writer or a production cache to perform the comparison.

| Legacy setting | BMZ setting and effective order | Evidence |
|---|---|---|
| `MZ_STD_DIR` | Nonempty `BMZ_STD_DIR` first, then legacy. Accepts root or std layout. Library lookup then installation/executable ancestors, XDG data `bmz` then `mz`, then embedded. Conflicting local shadow E0370; explicit relative import is different. | `pkg/book/resolve.blood:30`, `pkg/book/resolve.blood:120` |
| `MZ_LIBRARY` | `BMZ_LIBRARY` if present, else legacy. Extra roots: repeated `--root`, then `default_library` and `libraries` from XDG config `bmz/desk.toml` (only if absent, `mz/desk.toml`), then colon-separated environment paths. Home expansion supported. | `pkg/desk/src/host.blood:4`, `pkg/session/migrate_toml.blood:163`, `pkg/catalog/scan.blood:33` |
| `MZ_PLUGIN_CONFIG` | First nonempty `BMZ_PLUGIN_CONFIG`, then legacy, selects the **only** config. Otherwise search `plugins.json` in XDG config `bmz`, `mz`, then project. Alias binary/state paths relative to config. Qualified paths bypass aliases; bare filenames can resolve aliases first. | `pkg/plugs/config.blood:8`, `pkg/plugs/config.blood:120` |
| `MZ_VOCAL_BACKEND` | Explicit `--backend` where available; otherwise nonblank `BMZ_VOCAL_BACKEND`, then legacy command, then backend configuration. A resolved backend does not establish model availability. | `pkg/singer/config.blood:163` |
| `MZ_VOCAL_CONFIG` | Nonblank `BMZ_VOCAL_CONFIG` else legacy is a **first candidate**, not an exclusive file. Then project, XDG config `bmz`, `mz`; `vocals.json` before profile-only `voices.json`. Override relative to cwd; configuration-relative paths and home expansion matter. | `pkg/singer/config.blood:61`, `pkg/singer/config.blood:186` |
| `MZ_VOCAL_CACHE_DIR` | `BMZ_VOCAL_CACHE_DIR`, then legacy, else XDG cache, used as a **base** for `bmz/vocals/<project>/{phrases,formants}`. Not Rust’s shared cache format. Set an independent BMZ root: a legacy override alone can still place the new subtree under the old directory. | `pkg/singer/cache.blood:117`, Rust `crates/muz-plugins/src/vocal_runner.rs:662` |
| `MZ_VOCAL_CACHE_MAX_BYTES` | Nonblank `BMZ_VOCAL_CACHE_MAX_BYTES` then legacy, default 8 GiB. Zero disables external hits rather than using Rust’s default. `BMZ_FORMANT_CACHE_MAX_BYTES` separate, default 256 MiB. | `pkg/singer/cache.blood:166`, Rust `crates/muz-plugins/src/vocal_runner.rs:683` |
| `MZ_DAEMON` | **Ignored.** Verified sibling/current executable by default; `BMZ_DAEMON` allows an owner-checked absolute supervisor only, not a worker override. No Rust service launch or cross-attachment. | `pkg/relay/native/linux.c:159` |
| `MZ_PROFILE` | `BMZ_PROFILE` preferred. Render/stems treat `1`, `full`, `audition`, `offline` as profile on; nonempty profiling conflicts with required supervision. Desk check distinguishes modes. Isolated check compared offline/full at 480 and audition at 512, and exercised seek and play at both periods. | `pkg/bmz/main.blood:24`, `pkg/bmz/daemon.blood:99`, `tools/check-engine.py:279` |

### Native inventory

Current `devices list` and per-ID `inspect`: all 43 canonical names, categories, main/key channel counts and 248 parameter IDs in slot order agree on automation, f32 defaults and bounds, unit/scale checks, 60 percent and two sync designations. All 45 BMZ-advertised short aliases resolve in BMZ inspection; Rust’s CLI rejected those inspection names. This is not a claim that Rust scores lack the aliases. Rust’s nested domains, checkpoint support, label and per-voice fields are not preserved as the same JSON (`crates/muz-cli/src/cli_devices.rs:74`, `pkg/bmz/devices.blood:36`).

| Dispatch family | Canonical IDs | BMZ entry point |
|---|---|---|
| Basic / voice | `synth.studio`, `synth.drums`, `sampler.clean_strat`, `vocal.synth` | `pkg/voices/basic.blood:13` |
| Physical | `synth.waveguide`, `synth.woodwind`, `synth.string_instrument` | `pkg/sound/player.blood:174` |
| Banks / kit | `sampler.sfz`, `sampler.dir`, `sampler.zones`, `synth.kit` | `pkg/sampling/bank.blood:279` |
| Bus / filtering / dynamics | `bus.stereo`, `fx.gain`, `fx.hp`, `fx.lp`, `fx.bp`, `fx.eq`, `fx.dynamic_eq`, `fx.comp`, `fx.limiter`, `fx.gate`, `fx.transient` | `pkg/fx/dynamics.blood:39` |
| Parallel rack | `fx.rack` | `pkg/sound/processor.blood:201` |
| Time / modulation | `fx.delay`, `fx.stutter`, `fx.chorus`, `fx.allpass`, `fx.pitch_shift`, `fx.freq_shift`, `fx.sympathetic`, `fx.granular` | `pkg/fx/time.blood:28` |
| Space | `fx.reverb`, `fx.stage`, `fx.convolution`, `fx.spring` | `pkg/fx/space.blood:12` |
| Color / stereo | `fx.stereo`, `fx.rotary`, `fx.amp_crunch`, `fx.drive`, `fx.tape`, `fx.bitcrusher`, `fx.envelope_filter`, `fx.morph_filter` | `pkg/fx/color.blood:61` |

### Desk evidence

**Default Play refused a cold 5:01 native form.** In a private Xvfb window with paced silent output and no daemon, use 602 bars of 1/4 at 120 BPM, one native note, no tail, default whole-piece selection. Press Space. Desk remains stopped and says “select a nonempty passage up to five minutes for in-memory playback or review”. Fast mode checks the **selection**, not just remaining audio (`pkg/session/mixer_setup.blood:160`, `pkg/session/mixer_seek.blood:84`); the ten-minute bound is separate (`pkg/session/mixer_render.blood:56`). Exact playback caps planned output including tail; Bounce caps emitted frames. Streaming export is separate, but receipts over 14,400,000 frames or for arbitrary frame ranges are not reviewable (`pkg/session/deliver_receipt.blood:151`). Rust’s live engine streams by form (`crates/muzdesk/src/engine.rs:2201`).

Rendered the eleven Rust scene names below, eight additional BMZ names (`patch`, `health`, `vocals`, `record`, `review`, `keys`, `sketch`, `library`) and the dense study at 1240×820 and 800×560. All 40 produced PNGs of the expected size. Inspected contact sheets and compared images, not just return codes. The playable fixture included routing, pitch, patch, voice and a blind pair; no change in its saved project/store contents. These were **BMZ renders**, not a Rust golden-image comparison. Compare `crates/muzdesk/src/scenes.rs:13` with `pkg/desk/src/host.blood:15` and `pkg/desk/src/render.blood:43`.

| Rust name | BMZ destination | What the image does not prove |
|---|---|---|
| `default` | Arrange | No seeded later-section cue or sample review state. |
| `auto-lanes` | Arrange curves | One selected channel per visible track plus one auxiliary lane, not every lane per expanded owner. |
| `playing-meters` | Mix strips | A bounded excerpt is not a running device meter. |
| `mix-view` | Mix strips | No forced second-strip rail with seeded playback. |
| `signal-flow` | Flow list | Does not plant CPU readings or a frozen track. |
| `flow-devices` | Devices | Actual or unmeasured costs, not demo telemetry. |
| `signal-flow-graph` | Graph | Real routes; no forced hierarchy with sample cost. |
| `sketch-keys` | Armed Keys | Byte-identical to `keys` at both sizes and on a public example at 1100×700. No simultaneous roll and held chord. |
| `review-abx` | Review pair selection | No seeded revealed X. Interactive load, switch and reveal are separate. |
| `source-view` | Source | Selection can start on Trace rather than entry file. |
| `switcher` | Library picker | Not a modal over a working score. |

**Still open visually.** The inspector scene is named `patch`, not `patch-inspector`. Its image does not qualify the selected-node + collapsed-bank + feedback state, the Air shared-value/independent-state exercise, return focus, or multiple/uncalled instances. The narrow render and worker-loss window test are separate evidence. Still pair input with GPU results for empty, broken, stale, linked-scope, clipped-sustain, missing-resource and worker-loss states, narrow hit regions and high DPI. No blanket no-clipping or no-store-write claim beyond the observed fixture.

`check-engine.py` under concurrent corpus load failed a seek stress assertion on the rise fixture at a 512-frame period. It deliberately withholds producer work for 32,000 consumed frames. Reported producer starvation: 480 frames (`tools/check-engine.py:305`, `pkg/session/mixer_seek_check.blood:252`). The same check **passed in isolation** after the batch. This is a loaded stress-probe failure, not a measured hardware sink underrun or a demonstrated cause. The window uses a separate producer path (`pkg/desk/src/host.blood:238`). No reproduction-rate or Rust speed claim.

### Contracts beyond the original rows

These are source findings unless a measurement above says otherwise. They distinguish new design from silently missing functionality.

| Contract | Difference and next discriminator |
|---|---|
| Process / automation | `mz-daemon [ROOT] [SOCKET]`, hidden `--socket`, PATH discovery, shared compilation RPC and live counters are not compatible with project-keyed BMZ supervision. Restart without a root uses cwd. Compare `crates/muz-workspace/src/bin/mz-daemon.rs:13` and `pkg/bmz/daemon.blood:19`. Test two clients, implicit root and another build. |
| Error consumers | Unknown or ambiguous section errors can change exit 4 to 3 without the same candidate list. `changes list --json` uses `id`/`draft` rather than Rust’s `ulid`/`mutations` (`crates/muz-cli/src/cli_changes.rs:93`, `pkg/session/change_history.blood:181`). Reference-target validation can follow singer preparation. |
| Live graph and recovery | Rust’s hidden live-engine process owns the graph (`crates/muzdesk/src/engine/remote.rs:1`). BMZ uses a Desk task, a separate `bmz-output` sink and `bmz-host` plug-in helper (`pkg/desk/src/host.blood:236`, `pkg/output/native/linux.c:39`, `pkg/host/native/client.c:31`). The two-window test kills output and bounce children, not the graph or the editing window’s own sink. Graph-fault containment and same-window draft survival remain open. |
| Playing along | Rust merges score, replay and live gestures in one executor (`crates/muzdesk/src/engine.rs:3819`). BMZ adds a separate monitor return at 0.35 to the song (`pkg/sound/monitor.blood:20`, `pkg/output/src/worker.blood:471`, `pkg/output/src/takes.blood:124`). A nonlinear shared bus does not see the combined input. Verify the delivered signal with sounding accompaniment, not only paused monitoring. |
| Capture and recovery | Freeze and supervised Bounce start from saved sources plus live controls, not necessarily a Lab note draft (`pkg/session/freeze.blood:139`, `pkg/session/snapshot.blood:31`). Manual history seek stops playback and unpins the ID (`pkg/session/desk.blood:441`, `pkg/session/record.blood:257`). Test against Rust’s installed audible workspace, not every pending proposal. |
| Singer adapter | Rust’s prompt-directory and voice-filename search is not the bundled BMZ adapter’s explicit prompt/model contract (`scripts/mz_vocal_worker.py:534`, `pkg/singer/scripts/soulx_singer.py:965`). BMZ runner compatibility is wider than the v3 batch-only adapter. UID socket serialization is not the old file lock. With fallback enabled a setup failure may substitute an entire track (`pkg/singer/service.blood:178`). Test bad configuration, failed worker, cancellation and mixed cached groups separately. |
| Reuse and publication | Probe an explicit-form part derived from `audio_info(...).channels`: replace mono with stereo without changing text and compare warm vs fresh. Insert a nearer import between load and publish. A loaded-winner digest does not cover every absent candidate (`pkg/score/src/index.blood:130`, `pkg/session/publication.blood:5`, `pkg/journal/src/guards.blood:90`). These are risks, not observed stale writes. |
| Native/library APIs | Test `note.expr(8)` with a nonzero direct kernel event (`crates/muz-kernels/src/patch_interp/footprint.rs:375`, `pkg/patch/src/primitives.blood:90`). Check `pitchlfo_freq_lfo01` and `eg1_time1cc1` (`crates/muz-kernels/src/sfz.rs:2108`, `pkg/sampling/sfz_params.blood:145`). Rust’s all-track MIDI reader is a separate API from `import midi` (`crates/muz-interchange/src/smf_import.rs:45`, `pkg/session/smf_in.blood:81`). |
| External events | In a moving four-interval VST3 lane, step 2 needs normalized 0.5; BMZ’s range check and integer rounding are not equivalent. This is not an initial-value claim. CLAP bar number at the first 4/4 bar after a 3/4 bar must account for the earlier span. Compare `crates/muz-plugins/src/host.rs:2628`, `pkg/host/native/vst.cpp:324`, `pkg/sound/hosted.blood:166`, `pkg/host/native/clap.cpp:313`. Verify in a receiving host. |
| Old sessions | `com.plausiblyreliable.muz2.{instrument,fx}` became `com.plausiblyreliable.bmz.{instrument,fx}`. Distinct IDs intentionally allow coexistence (`PROPOSAL.md:359`); keep Muz2 for old sessions and use BMZ for new exports. Both use MZDS v2, but BMZ requires all twelve raw patch fields where Rust defaults six (`pkg/patch/src/daw_read.blood:118`). Rust’s optional MZSB continuation after MZDS is not ordinary ABI preset save; test these separately (`crates/muz-clap/src/instance.rs:568`, `pkg/clap/native/device.h:8`, `pkg/sound/plugin_preset.blood:34`). |
| Imports and settings | Archived config is not activated. An override lacking a profile can fall through to XDG `mz/voices.json` at runtime while migration omits that prompt (`pkg/session/migrate_inventory.blood:340`). Cache-named directories, excluded trees, links, `.muz-freeze` and external dependencies need explicit disposition (`pkg/session/migrate_inventory.blood:105`). A historical cache is not a BMZ hit. Selection also has size limits (64 MiB for source/config extensions, 1 GiB otherwise, `pkg/session/migrate.blood:30`). |
| Notes and decisions | Imported/Sketch notes can use ticks while CLI adds use frames. Do not interpret all spans as frames as suggested by `skills/bmz-note/SKILL.md:16`; inspect the unit (`pkg/session/review_records.blood:78`). Earlier approvals and pending changes are evidence, not automatically publishable. Selected batches require all selected edits, unlike Rust’s best-effort Apply All. |
| Helpers | CLAP packaging takes a prebuilt library and refuses replacement. JUCE tooling preserves controller state. Pianoteq `--mz/--muz` changes to `--bmz`, with different bare alias precedence. Singer adapter needs explicit prompt/model resolution; no v2 or old GPU-lock equivalence. See `tools/package_bmz_clap.py:22`, `tools/juce_state.py:81`, `tools/pianoteq_state.py:120`, `pkg/singer/scripts/soulx_singer.py:38`. |
| Development tools | Rust’s quick plan, hook options and per-step time/RSS/digest reports are not BMZ’s. A migration-only change need not select the migration integration gate. Render profile modes collapse to a boolean; do not compare as the old audition prepass. See `scripts/check.py:112` in Rust, `tools/check.py:128`, `tools/measure.py:108`, `pkg/bmz/main.blood:23`. |

## Order of work

This is a repair and qualification queue, not evidence that those repairs have shipped. Close each demonstrated failure with its negative **and** positive control; do not relax comparison thresholds or delete conflicting evidence.

| Priority and dependency | Deliverable | Exit evidence |
|---|---|---|
| P0 · exact output, before relying on render hashes (R2/5/6) | Key the effective event stream, including sample-rate rounding and clipped ramps. Invalidate incompatible entries from the old key scheme. | In clean caches, A → B and B → A warm prints equal their respective cold and fresh prints bit-for-bit. Unchanged inputs still hit. Verify full and sliced renders, stems, reviewed publication and changed rate/block boundaries separately. |
| P0 · integrity, before trusting Apply (C2/4/8/9, R6) | Resolve shared impact over the authoritative project, distinguish review range from edit impact, protect changes in resolution and classify receipt claims. | Member, spine and directory agree on affected feeders. Refuse stale or unacknowledged wider impact. An unchanged A receipt cannot silently stand for changed B. Verify cache annotations or mark them as unverified. Add a feeder between review and apply, then during publication. Race a new shadow import and replay after interruption. |
| P0 · false success, independent (R7/9/10, X1/4, O3) | Fix gate inputs/status, state decoding and inventory claims. Give excluded evidence a clear preserve/waive policy. | Both gate counterexamples fail in `check`, appear in `eval` and Desk Health, and preserve the bound nonsampler control. Support foreign baselines or disclose rollback limits. Wrong nested ID, malformed and foreign state cannot pass strict; matching nested state is single-wrapped or explicitly refused. Access checks reflect reality. Account for both members of every WAV/receipt pair; no source mutation. |
| P1 · compatibility, before treating old scores as covered (L1–12, S1–8, R1–5, X2/3) | Repair valid-score losses, explicit route targeting and the highest-risk silent changes. Define a versioned or otherwise explicit choice for stepped vs smooth tuning. | Re-run all 18 opens plus reduced vocal, filter, bus, recursion, SFZ and routing fixtures. Explain or eliminate warnings and schema/name deltas. Recompare both full schedules and chased ranges, MIDI, the 103 probes and all three audio passes under the selected policy. Diagnose the 12 residuals from zero; include a last off at form end and an actual exported tail. |
| G6b · daily-driver Desk, after review semantics settle (D1–16, C1/3/5/6, SCENE) | Unblock long playback, preserve historical takes and cue identity, clarify saved vs staged capture, improve trace and simultaneous views. | Test 300/301 s with and without release, fast/exact/Bounce, late cue, short loop, long-section review and a sounding last marker. Switch while playing. Compare Lab, Freeze and Record for a pitch edit. Hold live input over a shared limiter. Play A, edit B, seek A: retain A until explicit update. Exercise focused input, scrolling, grouping, curves, held notes, ABX and error recovery at small/large sizes with visual review. |
| G6c · production, after policy and correctness fixes (H1–5, Q1–4, O1–7) | Use available heavy native and plugin scores, real installed rigs where available, long capture, reopen and export. Compare Rust on the same machine and conditions, not unrelated timing reports. | Capture startup, second play, seek, control response and short frames under matched load; separate UI stalls from render and sink shortages. Include step, meter, automation, cache and fallback cases. Restore two distinct editor snapshots of one class. Qualify sink, live graph, host and offline-job faults separately, with a draft in the affected window. Pass relocated packages and migration with no unexplained loss. |
| G6d · attended, after rehearsal (X1–5, CUT) | Physical audio/MIDI, external singer and commercial devices where relevant, an actual DAW, blind listening and owner-approved migration. | Reopen the archive and an old session, verify routes, devices, sound and state after another save. Compare against muted stems one at a time. Disconnect/recover with overlapping notes, sustain and panic. Complete a real blinded choice including releases, then reopen both recordings and the decision. Include a Rust-created decision and media in both engines. Record versions and device. Compare old/new trees, restore the untouched original, obtain approval. No retirement on automated checks alone. |

## Reading the coverage ledger

One entry for each of the 18 commands and 76 numbered requirements in [SURFACE.md](SURFACE.md), plus CAT, SCENE and CUT. Each row identifies the most consequential disposition, not a percentage of the feature. **Scoped** = named controls matched, **Partial** = a reachable subset with differences or missing proof, **Gap** = concrete loss or incorrect behavior in source or execution, **Changed** = a replacement contract, **Extra** = BMZ-only surface, **Open** = acceptance outstanding. A different UI or stricter safeguard need not be reverted. Rows overlap: one defect can affect several commands and workflows. Do not read these counts as a defect total or a parity score.

**Evidence key.** Each code identifies relevant checks, not a claim that every interaction or exception in the row ran. Unless a result is stated in the preceding sections, treat individual differences as source findings. A cited test is a way to investigate, not by itself evidence of execution. Names in parentheses denote `tools/check-NAME.py` unless noted. The locators are entry points into the two implementations and a representative consumer/test, not blanket pass stamps. Rust paths are relative to the pinned muz2 checkout, BMZ paths to this repo.

| Code | Evidence and bounds |
|---|---|
| I | Fresh inventory: registry extraction, CLI help, list/inspect, docs, tokens and formatted copies above; `embed_book.py` and `embed_docs.py` checks. |
| C · E | Fresh detached `check-projects.py --include-hidden` for verdict/target multiplicity and diagnostic codes, not prose; `check-events.py` for selected written/performed fields. Local packs where available. Plus acoustic and resources checks. |
| N | `check-schedule.py` with `build-reference-events` from the pinned source, no pack mount. `--probes`, normal full tree, then `--sample-rate 44100 --block-size 127 --frames 150001:250123`. Initial debug batches exceeded their time limit. Counts use completed optimized runs only (`CARGO_PROFILE_DEV_OPT_LEVEL=3`, `CARGO_PROFILE_DEV_DEBUG_ASSERTIONS=false`, `CARGO_PROFILE_DEV_OVERFLOW_CHECKS=false`). |
| A | `check-audio-compat.py`; `check-corpus-audio.py` with `build-reference-audio`, `--frames 24000 --builtin-vocals --packs` with local path, one of `--onset`, `--busy`, `--release`. Project, event, schedule and PCM checker self-checks passed. |
| M | Interchange and midi-events checks plus a one-off direct comparison. Regenerate with each CLI’s `dawproject PATH -o fresh.mid` inside the read-only project sandbox. Check bytes, then decode VLQ deltas, running status, track order, all metadata including names and end-of-track, and channel bytes through EOF. Report whole-file and channel-only equality separately. |
| G | Focused disposable CLI, file, ZIP and live window probes described above; not permanent tests. |
| P · F | Native/device (devices, kernels, routing-compat, physical, jit) and file/evidence (record, evidence) checks passed. These include BMZ self-comparisons, not independent Rust validation of every parameter. |
| W · J | Writing, docs, skills; journal, daemon, changes, review, decision and migration checks passed. Grouped by workflow, not a single uninterrupted session. |
| H | Host, external, vocals fixtures and `make -C pkg/clap qualify` passed. Linux host replay against **BMZ** stems at 44.1/48 kHz (aligned bit equality through form, peak residual below −120 dBFS including tail) is not a Rust, commercial host or configured model test. |
| U · T | Actual BMZ scene readbacks, private Xvfb window checks, output and monitor fixtures; engine had the loaded failure and isolated pass above. Null/silent paths cannot prove hearing. |
| Z | Fresh headless and full Linux archives passed dist and relocated cutover checks with the current Rust CLI as rollback reference. The development wrapper’s runpath was rightly rejected; used portable products rebuilt from the same frozen inputs. Xvfb Sketch edit/save/relaunch, take equality, parsed archive, embedded WAV and SMF readback, originals preserved. Rollback proof covers hashes and Rust static checking of the two source originals, not restored old decisions or audio. Not a DAW. |
| S · B | Source/test inspection only for the cited risk; **B** marks historical evidence (earlier examples run on the same BMZ revision), not rerun for this report. |

**97 dispositions:** 6 Scoped, 51 Partial, 32 Gap, 5 Changed, 2 Extra, 1 Open.

### Commands

| ID | Status · evidence | Working surface and remaining difference | Rust → BMZ; consumer |
|---|---|---|---|
| `tokens` | Scoped · I W | Whole stdin: ordered kind and UTF-8 byte spans including trivia. All shared public sources agree; fragment highlighting and recovery while typing can differ. | `crates/muz-cli/src/cli_tokens.rs:14` → `pkg/bmz/syntax.blood:15`; `tools/check-writing.py:170` |
| `fmt` | Scoped · I W J | Recursive roots, check-only exit 1, parse refusal, leased journal writes. Same public output; token/role/boundary guards replace Rust’s spanless AST check. Not a universal equivalence proof. | `crates/muz-cli/src/cli_fmt.rs:20` → `pkg/bmz/syntax_files.blood:98`; `tools/check-writing.py:201` |
| `eval` | Partial · E W G | Expressions, assumptions, clock, routing and performances; adds staged and event views. Vocal JSON and failing-check projection differ. Not an interchangeable topology schema. | `crates/muz-cli/src/cli_eval.rs:32` → `pkg/session/project.blood:121`; `tools/check-writing.py:266` |
| `check` | Gap · C G | Static, acoustic, baselines, reference, resource and standalone inventory paths. Two false successes, extra routing warnings, and a false file verification (R7–10). | `crates/muz-cli/src/cli_check.rs:62` → `pkg/session/acoustic.blood:74`; `tools/check-acoustic.py:157` |
| `render` | Gap · A F G | Whole, part, section, solo, preview, receipts, rate/depth/tail and fresh controls; adds staged, span and interpreter. Exact warm output can be stale after an edit. | `crates/muz-cli/src/cli_render.rs:19` → `pkg/session/deliver.blood:20`; `tools/check-record.py:155` |
| `stems` | Partial · F | Tracks, buses, output taps, section, WAV/WavPack/both and previews. Collision handling differs; not every daemon/local combination compared. | `crates/muz-cli/src/cli_stems.rs:21` → `pkg/session/deliver.blood:20`; `tools/check-record.py:155` |
| `devices` | Partial · I H | List, inspect and state with class, load and output. Adds scan and alias lookup. Descriptor fields changed; fixture plug-ins only. | `crates/muz-cli/src/cli_devices.rs:13` → `pkg/bmz/devices.blood:4`; `tools/check-kernels.py:119` |
| `vocals` | Changed · H | Per-part or track 48 kHz files, fresh and selected backend; adds cache-only warm. Repeating into existing takes can fail. Not a production voice test. | `crates/muz-cli/src/cli_vocals.rs:18` → `pkg/session/singing.blood:69`; `tools/check-vocals.py:214` |
| `desk` | Partial · U T | Project, library, scenes, size, silent, MIDI, daemon modes and headless checks. Process, default state and self-test protocols changed; 301-second Live failure. | `crates/muz-cli/src/cli_desk.rs:12` → `pkg/desk/src/desk.blood:5`; `tools/check-engine.py:107` |
| `daemon` | Changed · J U | Status, stop and restart; adds serve and cancellation. Project identity replaces arbitrary sockets. No drop-in live telemetry or service CLI (O6). | `crates/muz-cli/src/cli_daemon.rs:30` → `pkg/bmz/daemon.blood:19`; `tools/check-daemon.py:68` |
| `note` | Partial · J | List/add with part and section, plus frame spans, attachments and guarded mutations. Nonempty attachment strings are not proof of retrievable media. | `crates/muz-cli/src/cli_collab.rs:17` → `pkg/session/listen.blood:282`; `tools/check-review.py:73` |
| `request` | Partial · J | Question, candidates, recommendation and answers persist. Invitation, duplicate and blind-selection semantics differ; not a completed listening panel. | `crates/muz-cli/src/cli_collab.rs:36` → `pkg/session/listen.blood:22`; `tools/check-review.py:86` |
| `stage` | Gap · J G | Preview, local, linked, indexed control, bus acknowledgement, target and rewrite. Compiled scope can exclude a second reader. Declaration targets narrower. | `crates/muz-cli/src/cli_collab.rs:64` → `pkg/session/changes.blood:161`; `tools/check-changes.py:89` |
| `apply` | Gap · J F G | Ordered CLI apply requires a reviewed receipt, independent render and guarded publication. Incomplete member scope can pass. Section evidence need not cover every affected passage. | `crates/muz-cli/src/cli_collab.rs:98` → `pkg/session/change_batch.blood:137`; `tools/check-evidence.py:299` |
| `changes` | Partial · J | List/all, preview, rebase and discard. Check `complete`, not just exit 0. Broken-source history can list unknown applicability; discard needs compilation. | `crates/muz-cli/src/cli_changes.rs:20` → `pkg/session/change_history.blood:35`; `tools/check-changes.py:49` |
| `dawproject` | Gap · M G | Archive, optional stems, MIDI and strict fidelity reports. Different suffix/preflight policy; nested CLAP state can pass strict with an incompatible inner ID. | `crates/muz-cli/src/cli_dawproject.rs:19` → `pkg/session/handoff_export.blood:21`; `tools/check-interchange.py:61` |
| `import midi` | Partial · M | Track/channel choice, exact or bounded readable part, stdout or guarded new file. Extra edge verification, mixed meter support and source limits. Library event reader missing (X3). | `crates/muz-cli/src/cli_import.rs:21` → `pkg/session/smf_in_part.blood:157`; `tools/check-interchange.py:435` |
| `docs` | Scoped · I W | Index, nine topics, all tested aliases and unknown-topic exit; adds skills and JSON. Embedded signatures checked, not prose identity or every tutorial. | `crates/muz-cli/src/cli_docs.rs:6` → `pkg/bmz/docs.blood:5`; `tools/check-docs.py:26` |

### Language and musical interpretation

| ID | Status · evidence | Working surface and remaining difference | Rust → BMZ; consumer |
|---|---|---|---|
| `L1` | Gap · I E G | Declarations, trivia, notation modes, lyrics, splices and recovery. Ordinary multiline quoted lyrics fail despite public token parity; do not infer a lexer defect. | `crates/muz-syntax/src/parser.rs:24` → `pkg/syntax/syntax.blood:20`; `pkg/syntax/syntax_tests.blood:21` |
| `L2` | Partial · C E | Single, spine, member, imports, aliases, ambiguity, cycles, assumed dry buses and assets. External binding, imported clocks, inferred form and directory membership differ. | `crates/muz-score/src/compiler/loading.rs:203` → `pkg/book/load.blood:69`; `pkg/book/load_tests.blood:13` |
| `L3` | Partial · W S G | Closures, defaults, lists/records, spreads, slicing, lazy conditions, math, reflection and seeded calls. Recursion guard rejects a valid 100-call probe. No full seed-stream comparison. | `crates/muz-score/src/eval.rs:2466` → `pkg/muse/calls.blood:48`; `pkg/muse/evaluate_tests.blood:17` |
| `L4` | Partial · I S | Units, roles, patterns, devices and dimensional curves. Native cents vs semitones preserved in examples of lens logic; annotation and pure-capture rules differ. Need paired edit/reopen. | `crates/muz-sema/src/types.rs:61` → `pkg/muse/parse.blood:89`; `pkg/muse/evaluate_tests.blood:78` |
| `L5` | Partial · E N | 960,000 PPQ, pickup, occurrences, local meter, ramps/inverse, fermatas, fitted copies and tails. Inferred duration may arrive after harmony evaluation. No all-laws audio proof. | `crates/muz-types/src/lib.rs:18` → `pkg/conductor/layout.blood:108`; `pkg/conductor/clock_tests.blood:16` |
| `L6` | Partial · S | Chord qualities, slash bass, tension, repeats, modes, local masking and key fallback. Early MIDI bounds can prevent register folding. Check overlapping local declarations and high degrees. | `crates/muz-syntax/src/chord.rs:72` → `pkg/conductor/chord.blood:14`; `pkg/conductor/clock_tests.blood:83` |
| `L7` | Partial · E S | Fractional lengths, endings, grace, dynamics, ties, glide, slur, ring and drum articulations. Mixed mutes/glides and annotated rests need targeted differentials. | `crates/muz-sema/src/query.rs:924` → `pkg/notate/score.blood:30`; `pkg/notate/notate_tests.blood:19` |
| `L8` | Gap · E G | Ranked overrides, pickup/spill, replacement and lyric alignment. Override bars count globally rather than locally. Vocal placement and multiline cases rejected. | `crates/muz-score/src/compiler.rs:2178` → `pkg/score/src/placement.blood:209`; `pkg/score/src/score_tests.blood:98` |
| `L9` | Gap · G E N | Lists, layers, voicing, fitted edges and control lanes. Three forms of named-part string coercion fail despite the registered function. Signed starts and clipped smooth lanes also differ. | `crates/muz-score/tests/W_query_repairs.rs:29` → `pkg/muse/pattern.blood:134`; `pkg/muse/pattern_tests.blood:7` |
| `L10` | Gap · G N | Ordered modifiers, filter snapshots, humanization and timing bounds. Generated releases are missed in syllable-based validation, not generally absent. Pure lowering and filter nesting also differ. | `crates/muz-score/src/eval/modifiers.rs:642` → `pkg/perform/modifiers.blood:227`; `pkg/perform/perform_tests.blood:19` |
| `L11` | Gap · E G | Generic, string, wind and voice plans, steals, fingering and syllable extension. One singer changing mode between sections fails. No voice-target permutation proof. | `crates/muz-score/src/compiler.rs:2094` → `pkg/perform/voices.blood:94`; `pkg/score/src/score_tests.blood:292` |
| `L12` | Partial · E W | Parent and dependency spans, staged trace, assignments and performed releases. Warm reuse tests are selective; compare fresh vs warm list relocation, gain-only and patch-table edits separately. | `crates/muz-sema/src/query.rs:307` → `pkg/score/src/index.blood:108`; `pkg/score/src/score_tests.blood:125` |

### Sound, devices and routing

| ID | Status · evidence | Working surface and remaining difference | Rust → BMZ; consumer |
|---|---|---|---|
| `S1` | Gap · P S G | Instrument and stereo effects, helper expansion, state, feedback, fixed controls and 1/2/4× oversampling. Mixed call rejected; fixed lists, unit checks and expansion limits differ. | `crates/muz-sema/src/patch.rs:691` → `pkg/patch/src/ports.blood:112`; `pkg/patch/src/frontend_tests.blood:59` |
| `S2` | Gap · P A S | JIT and interpreter share state, delay and FIR. JIT is hybrid, not Rust’s callback-free scalar path. `note.expr(8…255)` parses but returns zero (kernel gap; not a claim about named score lanes). | `crates/muz-kernels/src/patch_interp/footprint.rs:375` → `pkg/patch/src/primitives.blood:90`; `pkg/patch/src/backend_ops_tests.blood:56` |
| `S3` | Partial · P S | Bowed families, seats, divisi, stops, shifts and rolls. Stacked markings and refusal detail differ. Register/seed test located, not run here. No arbitrary tuning proof. | `crates/muz-perform/src/string_plan.rs:466` → `pkg/perform/strings.blood:34`; `pkg/voices/string_tests.blood:86` |
| `S4` | Partial · P H S | Continuous scored bore, pressure, tongue and slur. Exported CLAP allocates per slot and loses note-off velocity. Compare legato and release at that boundary. Physical models remain experimental. | `crates/muz-clap/src/instance.rs:1024` → `pkg/sound/plugin_voice.blood:116`; `tools/check-audio-compat.py:316` |
| `S5` | Partial · P A S | WAV, FLAC, WavPack, reverse, warp, zones, velocity and choke. Score RMS slicing is not Rust’s separate stereo/spectral API. Alias rejection test located, not freshly run. | `crates/muz-kernels/src/samples.rs:71` → `pkg/waves/decode.blood:49`; `pkg/sampling/play_tests.blood:59` |
| `S6` | Gap · P A S | SFZ inheritance, defines, layers, switches, CC, sequence, sustain and releases. Include fallback, legacy LFO forms and numbered envelope sustain differ. Installed-map coverage incomplete. | `crates/muz-score/src/eval.rs:7412` → `pkg/sampling/sfz.blood:102`; `pkg/samples/src/sfz_tests.blood:3` |
| `S7` | Gap · P S G | Pre/post taps, keyed dynamics, pad splits, solo closure, racks and cycles. Shared bus-input controls missing; pre+post to one return rejected. An insert named `out` can bind the fader. Expanded kit trim differs. | `crates/muz-score/src/topology.rs:288` → `pkg/wire/topology.blood:62`; `pkg/wire/execution_tests.blood:72` |
| `S8` | Partial · P S | Automation order, step/smooth/cut, beat lookback, stage, reverb and IR paths. Live overrides replace instead of trimming automation; solo edges and tempo precision differ. Compare swept tempo and held slices. | `crates/muz-score/src/topology.rs:1283` → `pkg/wire/automation.blood:25`; `pkg/wire/route_tests.blood:112` |
| `CAT` | Scoped · I P | All 43 canonical devices dispatch, 248 parameters align on tested metadata. One varied control per device does not cover all settings. See native inventory and state limitations below. | `crates/muz-types/src/devices.rs:40` → `pkg/device/catalogue.blood:33`; `tools/check-kernels.py:119` |

### Render, reuse and validation

| ID | Status · evidence | Working surface and remaining difference | Rust → BMZ; consumer |
|---|---|---|---|
| `R1` | Partial · A H | Block graph, ordered sums, separate detectors, priming and silence tail. Live latency high-water handling differs; offline moving latency can fail instead of restarting. Not general state-skip equivalence. | `crates/muz-rt/src/lib.rs:13` → `pkg/sound/dispatch.blood:9`; `tools/check-record.py:245` |
| `R2` | Gap · F G | Sections and spans normally checked against BMZ full renders. PCM coverage or replay from zero, not resumable Rust kernel state. Full cache identity counterexample; no general bounded exact seek. | `crates/muz-render/src/render.rs:457` → `pkg/session/cache_store.blood:177`; `tools/check-record.py:137` |
| `R3` | Partial · F P | Approximate preview discloses reattack, rejected for gates. Mix selection retains sends and keys; stems are taps. Fixed 256-frame preview grid, no preview stem replay. Distinct from Desk chase. | `crates/muz-render/src/render.rs:65` → `pkg/sound/engine.blood:278`; `tools/check-record.py:223` |
| `R4` | Changed · F | Float, dithered 16-bit, 24-bit, clips, WAV and WavPack. Exclusive per-file publication instead of replacement; no group crash-atomicity claim. | `crates/muz-cli/src/cli_render.rs:260` → `pkg/waves/writer.blood:35`; `tools/check-record.py:245` |
| `R5` | Gap · F G S | Confirmed stale full PCM hit after a clipped-ramp edit. Prefix, stem, vocal and take reuse have separate dependencies. Excluded-track solo-tail risk is unproven. | `crates/muz-render/src/render.rs:496` → `pkg/session/cache_identity.blood:77`; `tools/check-evidence.py:52` |
| `R6` | Gap · F G S | Changed scheduled audio with unchanged realization ID. Proof checks PCM; cache request flags are not independently attested. Exact timing of a nonreviewable bounce does not certify voice quality. | `crates/muz-render/src/receipt.rs:26` → `pkg/session/deliver_receipt.blood:181`; `tools/check-evidence.py:299` |
| `R7` | Gap · C G S | Assertions, range, overlap, diction, overrun and zone coverage. Release and no-part false successes. Also compare generic vs track-specific players on rolled strings. | `crates/muz-score/src/check_rules.rs:430` → `pkg/gate/score.blood:13`; `tools/check-writing.py:525` |
| `R8` | Partial · C | Full, section, any, occurrence, route and master metrics; silence, nulls and references tested. No independent all-meter numerical equivalence or long-reference memory qualification. | `crates/muz-gates/src/capture.rs:20` → `pkg/session/acoustic.blood:5`; `tools/check-acoustic.py:79` |
| `R9` | Gap · C G | Verdicts, skipped rows and baseline joins. Confirmed Rust rollback reader fails on BMZ’s Skipped row. Reverse direction and normal controls worked. | `crates/muz-cli/src/cli_check.rs:385` → `pkg/gate/report.blood:190`; `tools/check-acoustic.py:162` |
| `R10` | Gap · C G | Inventory covers source, takes, sample maps and external configuration without hosting. Unreadable empty module labeled readable. Playback still says unverified. Names and phonemes remain sensitive. | `crates/muz-cli/src/resources/instruments.rs:23` → `pkg/session/inventory_external.blood:35`; `tools/check-resources.py:58` |

### Desk

| ID | Status · evidence | Working surface and remaining difference | Rust → BMZ; consumer |
|---|---|---|---|
| `D1` | Partial · U W | File, project, library, roots, filters, folds, ranking, switching and New → Keys → Sketch. Startup, freshness and discovery differ; split checks do not prove a seamless capture-to-project journey. | `crates/muz-cli/src/cli_desk.rs:40` → `pkg/desk/src/library.blood:19`; `pkg/catalog/catalog_tests.blood:11` |
| `D2` | Partial · U T S | Seek, snap, zoom, follow, loop handles, group/sort, expression and peaks. One selected channel per visible track plus auxiliary loses simultaneous same-owner lanes. No gapless-switch or FPS claim. | `crates/muzdesk/src/keys.rs:348` → `pkg/desk/src/timeline_view.blood:126`; `pkg/desk/src/studio_tests.blood:16` |
| `D3` | Partial · U S | Trace sounding notes and cycle owners, context and source spans. Clicking a strip meter does not trace that instant; source lines do not directly reselect owners. Test concurrent tones, not just file jumps. | `crates/muzdesk/src/lanes_view.rs:2086` → `pkg/desk/src/reading_page.blood:93`; `pkg/desk/src/studio_tests.blood:16` |
| `D4` | Partial · U W | Grids, drag, resize, undo, scoped review and writeback. No independent fractional Sketch window; group drag preserves offsets. Check projection, velocity and pending audition against saved form. | `crates/muzdesk/src/sketch_view.rs:441` → `pkg/desk/src/writing.blood:44`; `tools/check-cutover.py:121` |
| `D5` | Partial · U S | Piano/fourths, latch, sustain, velocity, panic and blur release. QWERTY is Keys-only, disarmed on ordinary exit; cannot play it alongside the editable roll. Physical panic unverified. | `crates/muzdesk/src/keys.rs:322` → `pkg/desk/src/writing.blood:195`; `pkg/keys/controller_tests.blood:7` |
| `D6` | Partial · W S | Wall/transport capture, replay, transpose, quantize and reversible selective transfer. Different landing and trim semantics; no complete physical input → edit → replay test. | `crates/muzdesk/src/noodle.rs:103` → `pkg/keys/capture.blood:13`; `pkg/keys/capture_tests.blood:3` |
| `D7` | Partial · U P | Strips, bank/filter, M/S, pan, chain, routing, follow and cost ranking. Nonmaster meters combine channels; missing isolated CPU pass. No loaded hardware or instantaneous trim claim. | `crates/muzdesk/src/mixer_view.rs:200` → `pkg/desk/src/mix.blood:114`; `pkg/desk/src/mix_scene_tests.blood:16` |
| `D8` | Partial · U F S | Freeze, refreeze and checksum reopen; downstream trim remains live. Synchronous capture, narrower cuts. Freeze reads saved score with live controls, not necessarily pending note edits. | `crates/muzdesk/src/state/audio/freeze.rs:61` → `pkg/session/freeze.blood:37`; `pkg/session/freeze_tests.blood:3` |
| `D9` | Gap · U F S | Auto, Live, Bounce, retry and history. Supervised capture can exclude draft music. In-range manual seek stops and unpins history. Subsequent Play is not locked to that take; no silent swap observed. | `crates/muzdesk/src/state/audio/bounce.rs:518` → `pkg/session/desk.blood:441`; `pkg/session/record_job_tests.blood:45` |
| `D10` | Gap · T G | Fast chase up to four seconds back, reusable performance and exact PCM. 301-second whole selection refused. Separate 600-second ceiling on fast span including release. Not Rust cue snapshots. | `crates/muzdesk/src/engine/live_chase.rs:459` → `pkg/session/mixer_seek.blood:84`; `tools/check-engine.py:305` |
| `D11` | Partial · T S | PipeWire, ALSA, Pulse, paced null, pedal and disconnect. MIDI attack waits for Desk dispatch; separate monitor mix. No physical hotplug, latency or device acceptance. | `crates/muzdesk/src/engine.rs:2054` → `pkg/output/src/midi.blood:88`; `tools/check-output.py:380` |
| `D12` | Partial · T U | Health, CPU, peak, job progress, missing frames, static/exact checks and cancellation. Test sink can count shortages. Not evidence of comparable DSP timing under load. | `crates/muzdesk/src/engine.rs:1374` → `pkg/desk/src/health_view.blood:90`; `tools/check-output.py:388` |
| `D13` | Partial · U T S | Watch, failed-load retention and explicit reopen after output-child loss. Restore may rewind a paused cue or lose a newer loop. Graph-process isolation and same-window draft survival not demonstrated. | `crates/muzdesk/src/state.rs:7130` → `pkg/desk/src/health_watch.blood:56`; `tools/check-windows.py:183` |
| `D14` | Partial · U H | Track vocal phrases, syllable seek/loop, score vs aligned timing, frozen/live distinction and cache warming. Per-track rather than whole-piece jobs. Missing fallback navigation; no model session. | `crates/muzdesk/src/vocals.rs:413` → `pkg/session/choir.blood:87`; `pkg/desk/src/choir_tests.blood:3` |
| `D15` | Extra · U S | Read-only patch graph/list in Mix and Source, search, isolate, ports, callers, nested definitions and source return. Verify caller focus and scroll restoration; no Rust graph viewer to match. | `crates/muzdesk/src/mixer_view.rs:2552` → `pkg/desk/src/inspector_keys.blood:44`; `pkg/desk/src/mix_scene_tests.blood:50` |
| `D16` | Extra · U P S | Mapped states, memory writer/reader edges, fixed, bound and scheduled controls. Not live signal meters. Verify stale labels across reload, history and capture; shared lowering alone is not visual proof. | `crates/muz-sema/src/patch/lists.rs:303` → `pkg/desk/src/inspector_detail.blood:19`; `pkg/desk/src/inspector_tests.blood:45` |
| `SCENE` | Gap · U S | All eleven reference names and extra views render. Combined Sketch/Keys and seeded revealed ABX states not reproduced. See scene evidence below. | `crates/muzdesk/src/scenes.rs:13` → `pkg/desk/src/host.blood:15`; `tools/check-windows.py:156` |

### Collaboration, consent and persistence

| ID | Status · evidence | Working surface and remaining difference | Rust → BMZ; consumer |
|---|---|---|---|
| `C1` | Partial · J | Immutable proposals, feedback and separate markers. Same-control coalescing on explicit stage, alternatives, tick vs frame span differences. Check occurrence targeting and archives on a broken project. | `crates/muz-proto/src/lib.rs:115` → `pkg/session/review_records.blood:105`; `tools/check-review.py:75` |
| `C2` | Gap · J G | Literal, field and call edits recompile and compare controls. No direct shared scalar/patch-default lens, narrower consent for identical readers, and confirmed missed feeders in a member open. | `crates/muz-score/src/lens.rs:478` → `pkg/session/changes.blood:161`; `tools/check-changes.py:89` |
| `C3` | Partial · W J | Scoped rewrites preserve source outside selection, use exact/quantized events, ties and safety refusals. Degree-relative and gate-only edges need independent reopen; unsafe crossing refusals can be intentional. | `crates/muz-score/src/lens.rs:1398` → `pkg/sketch/rewrite.blood:139`; `pkg/sketch/pinning_tests.blood:16` |
| `C4` | Gap · J F G | Ordered exact candidate and conflict checks. Incomplete feeder consent demonstrated. Section-only proof is documented, not whole-edit listening. CLI does not require playback. | `crates/muz-workspace/src/store/desk_changes.rs:49` → `pkg/session/change_batch.blood:25`; `tools/check-changes.py:119` |
| `C5` | Partial · J | Open or blind questions, recommendations, attachments, comments, paired leveling and chosen recordings. Check duration, identity and receipt policy separately. No attended validation. | `crates/muz-cli/src/cli_collab.rs:219` → `pkg/session/review_audio.blood:86`; `tools/check-review.py:86` |
| `C6` | Partial · J U | Same-position switching, randomized X, reveal, guess and unheard-pick confirmation. Device credit excludes silent/null. CLI can answer without listening; invitation, replacement recording and blind side channels need review. | `crates/muzdesk/src/state/comparison.rs:290` → `pkg/desk/src/review_listen.blood:72`; `pkg/desk/src/review_tests.blood:18` |
| `C7` | Changed · J U | Auto, required and forbidden modes, version checks, busy refusal, cancellation and restart. Client-supervised work, sealed snapshots and in-memory unsaved takes replace Rust service semantics. | `crates/muz-proto/src/lib.rs:575` → `pkg/relay/server.blood:77`; `tools/check-daemon.py:125` |
| `C8` | Partial · J U | Connection-bound edit and transport epochs, disconnect, expected revision and operation replay. Feedback advances generation without lease. Not automatic retry or proof of every concurrent interleaving. | `crates/muz-proto/src/lib.rs:256` → `pkg/desk/src/leases.blood:30`; `tools/check-daemon.py:68` |
| `C9` | Gap · J S G | Guarded bytes, membership, redo and roll-forward. Direct spine misses shared scope. Probe an import shadow added after load: not a claim a race was observed. | `crates/muz-workspace/src/store/membership.rs:77` → `pkg/session/publication.blood:5`; `tools/check-changes.py:76` |

### Hosting and singing

| ID | Status · evidence | Working surface and remaining difference | Rust → BMZ; consumer |
|---|---|---|---|
| `H1` | Gap · H S | CLAP and VST3 instrument/FX workers, automation, key input, state and faults. Stepped VST3 lanes and mixed-meter CLAP bar counts differ. Not proof of installed device behavior. | `crates/muz-plugins/src/config.rs:101` → `pkg/sound/hosted.blood:33`; `tools/check-devices.py:88` |
| `H2` | Partial · H U S | Raw, tagged, framed and preset state. Editor separate from playback. Retains per-instance captures but auditions one override; switch/quit expires them. Verify restore and explicit preset rebinding. | `crates/muzdesk/src/engine/remote/worker.rs:161` → `pkg/session/plugin.blood:55`; `tools/check-devices.py:115` |
| `H3` | Partial · H E | Pickup, diction, stress, extension, take and profile resolution. Prompt discovery and external articulation differ; no model acceptance. Also see L8 and L11 for compile losses. | `crates/muz-score/src/lyrics.rs:294` → `pkg/notate/lyrics.blood:74`; `pkg/notate/notate_tests.blood:227` |
| `H4` | Partial · H S | Phrase batching, padding, dependency keys, v3 requests and alignment. Bundled adapter lacks v2/unbatched path. Progress, diagnostics and concurrency differ. | `crates/muz-render/src/vocals.rs:21` → `pkg/singer/worker.blood:39`; `tools/check-vocals.py:245` |
| `H5` | Partial · H F S | Separate external/formant stores, preview misses, strict errors and opt-in fallback. Setup failure can trigger whole-track substitution. Dedicated vocals and embedded stems are not blanket fallback paths. | `crates/muz-plugins/src/vocal_runner.rs:146` → `pkg/singer/service.blood:178`; `tools/check-vocals.py:214` |

### Interchange and plug-in ABI

| ID | Status · evidence | Working surface and remaining difference | Rust → BMZ; consumer |
|---|---|---|---|
| `X1` | Gap · M G | Archive XML, markers, edits, sends, expression, device blobs and stems. Nested state accepted incorrectly. Caller-supplied stem PCM and solo topology differ from Rust library, not lost CLI flags. | `crates/muz-interchange/src/dawproject.rs:343` → `pkg/session/daw_device_external.blood:50`; `tools/check-interchange.py:353` |
| `X2` | Partial · M | SMF 1, 30,000 PPQ, conductor, releases, bends, RPN and CC88. All compared channel messages match, not all conductor titles. Check user RPN collisions and integrated tempo drift separately. | `crates/muz-interchange/src/smf.rs:70` → `pkg/session/smf_out.blood:13`; `tools/check-interchange.py:235` |
| `X3` | Gap · M S | CLI track/channel, FIFO, readable timing and validation. Missing library reader for all track names, numeric CC events and RPN-scaled pitch bends; not a regression in note-only CLI transcription. | `crates/muz-interchange/src/smf_import.rs:45` → `pkg/session/smf_in.blood:81`; `tools/check-interchange.py:331` |
| `X4` | Gap · M G | Strict vs outside-format reporting, preflight and destination preservation. Nested CLAP counterexample. No proof strict equals faithful reopening; both exports may reduce performance detail. | `crates/muz-interchange/src/lib.rs:62` → `pkg/session/handoff_export.blood:21`; `tools/check-interchange.py:353` |
| `X5` | Gap · H M S | Instrument and stereo FX, flush, restart, state and sidechain. IDs intentionally coexist. Missing optional continuation input and narrower raw patch state. No DAW or foreign runtime acceptance. | `crates/muz-clap/src/plugin.rs:96` → `pkg/clap/native/plugin.c:566`; `tools/check-clap-chain.py:276` |

### Qualification

| ID | Status · evidence | Working surface and remaining difference | Rust → BMZ; consumer |
|---|---|---|---|
| `Q1` | Partial · Z S | Relocated headless/full profiles exercised locally. Headless still needs X11 via host. Not clean-machine, foreign OS, hardware GPU or real device acceptance. | `crates/muz-cli/Cargo.toml:12` → `Makefile:24`; `tools/check-dist.py:77` |
| `Q2` | Partial · T P H S | Paced ring, native history and isolated CLAP checks. ABI gate enforces metered heap/lock activity, not late-call counts. One loaded seek failure. Not all-path real-time proof. | `crates/muz-rt/src/lib.rs:45` → `pkg/clap/native/check_audio.c:526`; `tools/check-engine.py:177` |
| `Q3` | Partial · U J | Dense generated study, GPU PNGs, window controls, journal interruption and reopen. Model layout, pixels and persisted state are different checks. No physical DPI or power-loss guarantee. | `crates/muzdesk/src/lanes_view.rs:2680` → `pkg/desk/src/dense.blood:86`; `tools/check-journal.py:62` |
| `Q4` | Partial · J Z U | Trace, scoped review, evidence refusal, idempotent apply, reopen, window save and output recovery. Not a single attended decision or confirmed same-window draft survival. | `crates/muz-workspace/src/store.rs:1306` → `pkg/session/change_batch.blood:137`; `tools/check-decision.py:98` |

### Assets, migration and operations

| ID | Status · evidence | Working surface and remaining difference | Rust → BMZ; consumer |
|---|---|---|---|
| `O1` | Scoped · I W | Seventeen editable modules, detached imports, embedded lookup and overrides. Byte parity and focused exercises, not proof of every evaluated binding. | `crates/muz-score/build.rs:11` → `pkg/book/embedded.blood:12`; `tools/check-writing.py:151` |
| `O2` | Partial · I W H | Six pack wrappers and representative alias, articulation and state probes. No assumption that referenced banks, vaults or commercial installations exist or play. | `packs/karoryfer.mz:511` → `packs/karoryfer.mz:511`; `tools/check-resources.py:199` |
| `O3` | Gap · J Z G | Plan, hash and staged copy. Notes/requests reopen; legacy pending edits, approvals and config are inactive. Adjacent receipt excluded. Legacy-only cache override can still write under its root. | `crates/muz-workspace/src/store.rs:696` → `pkg/session/migrate.blood:224`; `tools/check-migration.py:158` |
| `O4` | Scoped · I M B | Eleven shared examples plus BMZ decision tutorial. Fresh source and MIDI comparisons; broader static/acoustic example coverage historical, not a new full example run. | `examples/polyrhythm_etude/spine.mz:10` → `examples/polyrhythm_etude/spine.mz:10`; `tools/check-writing.py:25` |
| `O5` | Partial · I W S | Embedded topics, generated signatures, skills, walkthroughs and helper guidance. Check note offsets, detached imports, visualization and preset recipes against current tools. No blanket tutorial claim. | `crates/muz-cli/src/cli_docs.rs:6` → `pkg/bmz/docs.blood:5`; `tools/check-docs.py:26` |
| `O6` | Partial · Z H S | Linux relocation, metadata, licenses, tools, host and singer adapter. Service, packaging and helper interfaces changed. Platform layouts are not Windows/macOS qualification. | `crates/muz-cli/Cargo.toml:12` → `tools/dist.py:153`; `tools/check-dist.py:22` |
| `O7` | Changed · S T | Changed-package checking, hook, acoustic/release plans, edit/live/capture measurement. Quick path selections, fixtures, profile windows and counters differ; no Rust performance comparison. | `scripts/check.py:112` → `tools/install-hooks.py:37`; `tools/check.py:128` |

### Cutover

| ID | Status · evidence | Working surface and remaining difference | Rust → BMZ; consumer |
|---|---|---|---|
| `CUT` | Open · Z | Local relocated CLI/Desk, rollback, saved take and parsed handoff passed. DAW import, physical interruption/recovery, real installations and a human blind decision still required. | `crates/muzdesk/src/state/comparison.rs:602` → `pkg/session/handoff_export.blood:60`; `tools/check-cutover.py:47` |
