# BMZ · Offline manual

Write music in `.mz` text. The same score feeds the command line, Desk and offline exports. These pages are built into `bmz`: no project, network, display, audio service or separate documentation tree is needed.

| Command | Start here when… |
| --- | --- |
| `bmz docs lang` | Writing your first bar, building a pattern, routing or automating a patch |
| `bmz docs fields` | Looking up note fields, modifier access, patch ports and call signatures |
| `bmz docs std` | Choosing an embedded recipe, player, arrangement helper or mix strip |
| `bmz docs packs` | Installing sample libraries and configuring plugin wrappers |
| `bmz docs check` | Running the CLI, checking sound, rendering, exporting or importing MIDI |
| `bmz docs desk` | Playing, sketching, tracing, recording or reviewing a change together |
| `bmz docs skills` | Working through a note, a listening request, A/B verification or a visualizer |
| `bmz docs architecture` | Understanding clocks, trust boundaries, session state and recordings |
| `bmz docs friction` | Reporting a musical limitation safely or finding a workaround |
| `bmz docs index` | Returning to this page |

`bmz docs TOPIC --json` returns `topic` and `markdown`. Use `bmz COMMAND --help` for exact options; `bmz devices inspect fx.delay` lists control units, bounds and defaults. For example, `bmz docs fields | grep 'pattern.repeat'` searches this build's signatures.

Start in an empty directory. Save the first block from `bmz docs lang` as `study.mz`, then run:

```sh
bmz check study.mz
bmz eval study.mz 'span(line)'
bmz render study.mz --receipt -o first.wav
```

In a portable installation, put `bin` on PATH. Editable examples, modules, packs, skills and tools are under `share/bmz` beside `bin`; copy examples to a writable directory first. The full installation adds `bmz desk study.mz`. To use exported native devices in another host, put `lib/BMZ.clap` in its CLAP scan path and rescan. The instrument is **BMZ**, the stereo insert is **BMZ FX**. The manual and embedded modules also work with the headless CLI alone.
