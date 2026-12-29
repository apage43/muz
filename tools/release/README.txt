BMZ 0.1.0 • Linux x86-64 (glibc)

Extract into an empty directory. Keep bin, lib and share together. From that
new directory:

  export PATH="$PWD/bin:$PATH"
  bmz docs
  bmz check share/bmz/examples/polyrhythm_etude --no-daemon --json
  bmz render share/bmz/examples/decision --no-daemon -o decision.wav

Copy an example to a writable project directory before editing. Standard
modules and pack wrappers load from share/bmz before the embedded fallback.
Set BMZ_STD_DIR to use an alternative copy instead.
No sample vault, external plugin, model, prompt or user configuration is
included. The companion workflows are under share/bmz/skills.

Headless has no Desk, GPU library or playback worker. Its isolated plugin
host does not link X11 or open editors. Third-party plugins can still require
display libraries. Full adds X11 editors, Desk, output and wgpu-native.
In a graphical session with a working GPU driver, run:

  bmz desk --library --root share/bmz/examples

Desk uses PulseAudio by default. For PipeWire or ALSA set BMZ_OUTPUT to
pipewire or alsa.
For DAW use copy lib/BMZ.clap into a CLAP scan directory such as ~/.clap,
then rescan. Keep BMZ distinct from older instruments. Only run trusted
plugins and singer commands: isolation handles failures, not malicious code.

See share/bmz/manifest.json for this archive's profile, toolchain, input pins,
file checksums, required system shared libraries and symbol versions. Install
the matching system libraries; this is not a statically linked distribution.
System libraries and drivers retain their own terms and are not bundled.
See share/bmz/licenses for the dependency notices, including the CMU
dictionary, Blood runtime and toolkit, CLAP and Steinberg VST3 interfaces.
VST is a trademark of Steinberg Media Technologies GmbH. The upstream muz2
modules, examples, wrappers and code used in adapted helpers retain the MIT
terms in muz2.LICENSE. This assembled BMZ package is for local/internal use;
no public redistribution grant is made for BMZ as a whole. Check permissions
and all third-party terms before sharing binaries or preset data.

Optional external singing

The built-in voice needs no Python. The supplied SoulX adapter accepts
single-track requests and v2 or v3 batches. For external singing,
activate the Python environment of an existing licensed offline SoulX-Singer
installation (python3 on PATH, PyTorch, NumPy and the model's dependencies;
SoundFile, SciPy, g2p_en and praat-parselmouth support additional processing).
Set BMZ_SOULX_DIR to its absolute installation directory. It must contain
cli/inference.py, soulxsinger/config/soulxsinger.yaml,
soulxsinger/utils/phoneme/phone_set.json and
pretrained_models/SoulX-Singer/model.pt. Use only authorized prompt audio.
In the project, put a profile matching the voice ID in voices.json, e.g.

  {"voices":{"alto":{"prompt_wav":"alto.wav","prompt_text":"ah"}}}

Set BMZ_VOCAL_BACKEND=soulx in the environment and run bmz vocals . --warm
in that project. Leave bin/soulx_singer.py next to bmz. A configured backend
failure stops export by default; unset the override to return to configured
or built-in singing. The archive does not install model dependencies.

Preset and plugin tools (Python 3.10+, no additional Python packages)

Run each helper under share/bmz/tools with --help for the full options.
Use juce_state.py --unwrap old.state --payload edit.xml, then --wrap edit.xml
--template old.state --state new.state and --check new.state --xml edit.xml.
This preserves reserved bytes, trailers and any MZV3 controller; a byte check
does not validate the plugin's own XML schema.

For licensed Linux Pianoteq 9.2.4 use pianoteq_state.py --plugin piano
--fxp MyPreset.fxp -o piano.state or --preset with the exact factory name.
Use a trusted VST3 path or plugin alias. BMZ_PLUGIN_CONFIG (legacy:
MZ_PLUGIN_CONFIG) selects one registry; otherwise search bmz/plugins.json
then mz/plugins.json under the XDG config root, then ./plugins.json. Registry
paths are relative to that file. Capture uses a private copy of activation
preferences and re-saves through bmz devices state. Factory capture also
requires the matching standalone. Use --inspect to check a component offline.

For old Muz2 DAWProject archives with raw MZDS v1 states, run:
  python3 share/bmz/tools/recover_dawproject.py old.dawproject -o new.dawproject --bmz bin/bmz --plugin lib/BMZ.clap
The destination must be new. This runs the supplied plug-in. Use
--keep-patches only for a partial recovery: the old patch devices keep their
Muz2 IDs and may not play. Keep the originals and compare the new mix.

package_bmz_clap.py --platform linux --cdylib lib/BMZ.clap --out bundle
lays out a supplied library without running it. Supply a Windows DLL for
--platform windows or a macOS dylib for --platform macos. Layout is not a
port, signature, host qualification or proof of execution on those systems.
