---
name: mz-visualizer
description: Build title-free, branding-free musical performance visualizers driven strictly by `FormSpine` structure, chord progressions, and per-track/bus audio stems from `mz`.
---

# `mz-visualizer` — FormSpine- and Stem-Driven Performance Visualizers

Use this skill when generating offline audio-reactive visualizations or animated score/energy views from a `.mz` piece.

## Core Design Principles

1. **Title-Free and Branding-Free Canvas:**
   - Render pure musical geometry, motion, and color driven by the piece itself.
   - Do **not** overlay song titles, artist/composer names, logos, tool watermarks, or promotional text banners on the visual frame.
2. **Structure-First (`FormSpine`) + Audio-Reactive (Stems):**
   - Drive macro composition shifts (camera pacing, palette temperature, geometric density, symmetry) from `FormSpine` section boundaries, meter changes, tempo ramps, and `ChordSpec` harmonic tension.
   - Drive micro motion (pulses, filaments, particle impulses, luminance) from isolated per-track and bus stems (`drums`, `bass`, `guitars`, `keys`, `vocals`, FX buses) rather than a single squashed master bus.
3. **Headless & Deterministic:**
   - Render frames offline at a fixed frame rate (for example, `60 fps` or `30 fps`) indexed directly from `FormSpine::ticks_to_seconds` (`mz eval --json` timestamps) and sample frame counts.
   - Never open desktop GUI windows or play hardware audio during automated visualizer rendering.

## Workflow

### 1. Extract `FormSpine` Metadata and Per-Track / Bus Stems

Inspect resolved piece structure, lowered performance events/lyrics/gestures, and render isolated stems (including wet amp/sub-bus/FX bus taps via `--buses`) plus the final stereo mix:

```bash
mz check <piece_dir>
mz eval --json <piece_dir> > /tmp/vis_eval.json
mz stems --buses --format wav <piece_dir> -o /tmp/vis_stems
mz render <piece_dir> -o /tmp/vis_master.wav
```

Map the following musical signals from `/tmp/vis_eval.json` and `/tmp/vis_stems` into visualizer control envelopes:
- **Section & Form Transitions (`timeline.sections`):** Smooth crossfades or scene state transitions at exact resolved `start_s`/`end_s` times (`Seconds`).
- **Beat, Meter & Automation Grid (`timeline.sections[*].meter`, `meter_changes`, `tempo`, and `timeline.automations`):** Exact downbeat pulses, polymetric accents (`ScoreTick` at `960,000` PPQ), and macro automation waypoints (`waypoints[*].time_s`, continuing through the export tail) without beat-tracker drift.
- **Harmonic Tension (`timeline.sections[*].harmony`):** Color hue or interval geometry mapped from chord `root`, `intervals_semitones`, and `at_s` (note that `NC`/`-` spans emit `null` chord fields).
- **Performed Notes, Lyrics & Gestures (`performed.<part>.tones` & `performed.<part>.gestures`):** Sample-accurate `onset_s`/`release_s`/`dur_s`, `pitch_midi`, `velocity`, resolved syllable `lyric`/`phones`/`tags`/`slur`/`vocal`, and `gestures` (`time_s` with `kind` `"pitch_bend"`, `"control_change"`, `"keyswitch"`, or `"other"`) for lyric choreography, vocal tract animation, and expressive accents.
- **Per-Track & Bus Stem Envelopes (`<track>.wav` and `bus_<id>.wav`):**
  - Drum track / drum bus stems (sub-150 Hz band + transient flux) → radial impulse / impact scale.
  - Bass stem (RMS envelope, 40–160 Hz) → low-frequency field depth / slow warp.
  - Wet amp/harmony/guitar/keys/FX bus stems (spectral centroid & stereo width) → texture spread and shimmer.
  - Lead / vocal stems (pitch contour & mid-band energy, 300 Hz–4 kHz) → focal trajectory / ribbon luminance.

### 2. Enforce Smooth Visual Ergonomics

- Apply asymmetric attack/release smoothing to audio envelopes (fast attack `5–15 ms`, musical release `120–320 ms`) so transients feel tight without harsh strobing.
- Clamp peak flash luminance and frame-to-frame contrast changes to keep motion comfortable to watch.
- Support standard 16:9 (`1920x1080`) or square (`1080x1080`) outputs cleanly with zero aspect distortion.

### 3. Verify Headlessly

1. Render a short single-section verification clip first (`mz render <piece_dir> --section <sec#k> -o /tmp/vis_sec.wav`, never `--preview`) to confirm sync on downbeats, meter changes, and tempo ramps.
2. Spot-check representative PNG keyframes (intro, chorus peak, bridge meter change, outro decay) with an image reader to confirm:
   - Zero titles, captions, logos, or watermarks.
   - Balanced contrast and legibility across dynamic range (quiet intro vs full chorus).
   - No clipping, NaN/black frames, or audio/video drift.
3. Keep all rendered frames and encoded videos outside git repositories.
