---
name: bmz-visualizer
description: Generate a deterministic title-free BMZ PNG animation from exact performed events, bar and harmony timestamps and individual track and bus WAVs, without a display or beat guessing.
---

# bmz-visualizer · Picture a performance

Use only music and assets authorized for this purpose. Work offline, in a writable scratch directory outside version control. Set `VIS` to the installed `share/bmz/skills/bmz-visualizer` directory and `PIECE` to a trusted piece. The included Python 3 script runs the actual `bmz eval --json` and `bmz stems --buses --format wav --json` commands. It never opens an audio device or GUI. Check the source and providers first; stems can run native plugins and singers.

```sh
bmz check "$PIECE" --inventory --json
bmz check "$PIECE"
python3 "$VIS/visualize.py" "$PIECE" --section 'refrain#2' --fps 30 --size 640x360 --out proof
```

Start with a short occurrence from your own form. `proof/` must not exist. Inspect `timing.json`, then the first attack, a meter or harmony change, and the last decay in the numbered PNGs. Keep only musical geometry: no title, lyrics, captions, artist, logo, watermark or labels. The background should remain visible in silence. Verify motion against the individual stems, not just the master. Re-run without `--section` at e.g. `--size 1920x1080` or `--size 1080x1080` and `--fps 60` for a full sequence. Pass `--bmz PATH` for a specific executable.

- Frame boundaries use integer sample indices from the **stem receipt**, including the exact section origin and actual export tail. Score time comes from `timeline.sections`, `bars[].beats[]`, `harmony[].at_s` and automation waypoints. No constant-BPM interpolation or onset tracker.
- Resolve `track_performances` through the named generic or target player. The moving pitch lights use `tones[].onset_s`, `release_s`, `pitch_midi` and velocity; gesture times add accents. Notes held into a selected window remain visible. The timing file uses anonymous indices and keeps absolute event sample positions.
- The outer geometry uses per-track and bus stereo RMS with fast attack, slower release and bounded brightness. The separately captured `mix.wav` is the master from that same pass, never a sum of dry and wet stems. Keep the sidecar private: even timing can identify a work.

For an optional local video, use the same frame rate as the PNG run. The final image covers any fractional last frame. Use the supplied master, omit metadata and do not add titles:

```sh
ffmpeg -framerate 30 -i proof/%06d.png -i proof/mix.wav -map 0:v -map 1:a -map_metadata -1 -c:v libx264 -pix_fmt yuv420p -c:a aac -shortest proof.mp4
```

Keep generated media out of source control. Reject a stale, approximate or mismatched render; do not slide an event to make a guessed beat fit.
