#!/usr/bin/env python3
"""Compare synthetic audio: python3 tools/check-audio-compat.py build/bmz --reference mz

Requires NumPy. Select e.g. --family graph,fx.delay --family voice or use --list.
--json includes every channel, even on success. All deltas are candidate minus
reference at the original frame indices and gain. No alignment, resampling,
polarity correction, loudness matching, or substitution for a failed render.
"""

import argparse
import json
import os
from pathlib import Path
import runpy
import shutil
import struct
import subprocess
import tempfile
import wave

import numpy as np


kernels = runpy.run_path(str(Path(__file__).with_name('check-kernels.py')))
RATE = kernels['RATE']
FRAMES = RATE // 2
# Allow small float roundoff, not a shifted transient, phase flip, gain change
# or missing release. Edges are the first/last sample above -100 dBFS.
LIMITS = dict(active=1e-5, edge_frames=1, peak_error=2e-5, rms_error=2e-6,
              correlation=0.999999, envelope_error=1e-5, spectral_error=0.001)
WINDOW = RATE // 200  # 5 ms; the final partial window counts, too.
# These probes isolate rounding and pre-origin state. Even when an error is
# quiet here it can cross a threshold or feed back through the next effect.
EXACT_PROBES = {'drums.choke', 'graph.fader_lead', 'graph.send_lead', 'graph.send', 'graph.mix',
                'stress.modal_shelf', 'stress.granular', 'stress.freq_shift', 'stress.shift_impulse', 'stress.sympathetic',
                'fx.allpass', 'fx.freq_shift', 'fx.sympathetic', 'stress.rack_shelf', 'stress.rack_detector',
                'stress.sfz_stereo', 'stress.sfz_filter', 'stress.sfz_cascade', 'stress.studio_sine', 'stress.studio_vibrato',
                'stress.rack_align', 'rack.chase', 'sampler.mono_release', 'sampler.mono_one_shot'}
HEADER = 'piece compat\n' + kernels['HEADER']
# Explicit parts are common to both parsers. The quarter-second multitone
# stops halfway through the render, leaving room for echoes and effect tails.
STRIKE = 'part strike : Poly { score { | c4:q | } }\n'
GATED = 'part strike : Poly { score { | r:s c4:e r:s | } }\n'
PAIR = 'part strike : Poly { score { | c4:s d4:e r:s | } }\n'
PCM = 'sampler.zones([{path: "probe.wav", root: C4}], attack_ms = 0ms, velocity_track = 0)'
FEED = STRIKE + f'track feed = strike -> {PCM} -> '
KEY = GATED.replace('strike', 'pulses') + f'track keyer = pulses -> {PCM} -> master @ -6dB, pan = 35%\n'
COMP = ('bus wet = [fx.comp(threshold_db = -36dB, ratio = 8, attack_ms = 1ms, '
        'release_ms = 15ms, sidechain = keyer)] -> master\n')
MATH = '''patch arithmetic() : Fx {
  node x = audio.in_l
  node y = audio.in_r
  out stereo(tanh(x * 2.0) * 0.4, sin(y * 3.0) * sqrt(abs(y)) * 0.4)
}
bus wet = [arithmetic()] -> master
'''
MEMORY = '''patch pair(amount: Ratio = 25%) : Instrument {
  oversample(2)
  node body = (osc.sine(note.freq) + osc.sine(note.freq * 2.0)) * amount
  out stereo(body * env.adsr(2ms, 10ms, 100%, 12ms))
}
patch memory() : Fx {
  node echo = delay.read(13ms, max_s = 30ms)
  delay.write(echo, audio.in_l, feedback = 0.25, damping = 0)
  out stereo(audio.in_l, echo)
}
track source = strike -> pair(amount = 18%) -> wet
bus wet = [memory()] -> master
'''


def patch_voice(part, body, mode=''):
    options = f'voice_mode = {mode}' if mode else ''
    return (part + 'patch probe_voice() : Instrument {\n' + body +
            f'\n}}\ntrack source = strike -> probe_voice({options}) -> master\n')


def patch_probes():
    # A 100%-gate attack ends precisely on the form boundary. Unlike a
    # bounded release window, the exported WAV must include its decay.
    final = 'part strike : Poly { score { | a4:q | } with gate(100%) }\n'
    decay = '  out stereo(osc.sine(note.freq) * env.adsr(1ms, 5ms, 80%, 125ms) * 0.25)'
    yield 'patch.final_release', patch_voice(final, decay), ['source']
    # The same +7 st expression must be consumed only by the second patch.
    # The first oscillator reads the played key, the second reads key + lane.
    tuning = 'part strike : Poly = note(A4, 0.75beats, gate = 1.0).express({ tuning: 7 })\n'
    for name, freq in [('freq', 'note.freq'), ('explicit', 'note.freq * exp2(note.expr(3) / 12.0)')]:
        body = f'  out stereo(osc.sine({freq}) * 0.25 * note.gate)'
        yield 'tuning.' + name, patch_voice(tuning, body), ['source']
    bow = '''  oversample(2)
  node hit = bow_junction(osc.sine(note.freq) * 0.1, 0.2, 0.4)
  out stereo(hit * 0.15)'''
    strike = 'part strike : Poly = note(A4, 0.5beats).shift(0.05beats)\n'
    yield 'patch.bow', patch_voice(strike, bow), ['source']

    zero = '''  node env = env.adsr(1ms, 5ms, 80%, 0ms)
  out stereo(osc.sine(note.freq) * env * 0.25)'''
    for name, notes in [('gaps', 'c4:s r:s g4:s r:s'),
                        ('sustain', 'c4:s@cc(64,127) r:s g4:s@cc(64,0) r:s')]:
        part = f'part strike : Poly {{ score {{ | {notes} | }} with gate(100%) }}\n'
        yield 'patch.' + name, patch_voice(part, zero), ['source']
    # Change one thing at a time: coincident note-off/on, overlapping keys,
    # then the same overlap with legato enabled on both score and instrument.
    for name, mode, gate in [('adjacent', 'Mono', 100), ('overlap', 'Mono', 150),
                             ('legato', 'MonoLegato', 150)]:
        part = f'part strike : {mode} {{ score {{ | c4:s g4:s e4:s r:s | }} with gate({gate}%) }}\n'
        yield 'mono.' + name, patch_voice(part, zero, mode), ['source']

    for name, shape in [('hermite', 'smooth'), ('smooth_step', 'smooth_step')]:
        score = FEED + '''wet
patch volume(level: Ratio = 20%) : Fx {
  out stereo(audio.in_l * level, audio.in_r * level)
}
bus wet = [volume().id("trim")] -> master
''' + f'automate wet.trim.level = curve([[0beats, 10%], [0.125beats, 90%], [0.375beats, 25%]], "{shape}")\n'
        yield 'control.' + name, score, ['feed', 'bus_wet']

    # Overlapping chords exercise independent state and slot reuse. White
    # noise has an internal deterministic seed per voice and patch node.
    dense = 'part strike : Poly { score { | [c4 g4]:s d4:s [e4 a4]:s r:s | } with gate(110%) }\n'
    operators = {
        'noise': '''  node breath = noise.white()
  node hiss = noise.white()
  out stereo(breath * note.gate * 0.15, hiss * note.gate * 0.15)''',
        'mseg': '''  node shape = env.mseg([[8ms, 1, "smooth"], [35ms, 0.6, "exp"]], [[25ms, 0, "smooth"]], 0.6)
  out stereo(osc.sine(note.freq) * shape * 0.2)''',
        'saw_svf': '''  node saw = osc("saw", note.freq)
  node lp = filter.svf_lp(saw, 1400Hz, q = 0.85)
  out stereo(lp * note.gate * 0.2)''',
        'wavetable': '''  node wave = wavetable([[0, 1, 0, -1], [0, 0.4, 0.2, -0.6]], note.freq, 0.35, "bend", 0.3)
  out stereo(wave * note.gate * 0.2)''',
    }
    for name, body in operators.items():
        yield 'patch.' + name, patch_voice(dense, body), ['source']

    # A one-ULP change in a band-limited cycle can cross a quantizer
    # boundary. Keep the raw and reduced-resolution stems separate.
    cycles = [[((k * j) % 127 - 63) / 128 for k in range(128)] for j in (3, 17)]
    body = f'  node wave = wavetable({cycles}, note.freq, 0.35)\n  out stereo(wave * note.gate)'
    source = patch_voice(STRIKE, body).replace('-> master', '-> wet')
    yield 'patch.bands', source + 'bus wet = [fx.bitcrusher(bits = 13, downsample = 1, mix = 1)] -> master\n', ['source', 'bus_wet']

    # A compact kit embeds patch programs without an instance bank;
    # adding a pad insert expands it into independently configured tracks.
    kit = '''patch hit(level: Ratio = 20%) : Instrument {
  out stereo(level * noise.white() * 0.25 * note.velocity)
}
patch marker() : Instrument {
  out stereo(osc.sine(note.freq) * 0.05 * note.gate)
}
part strike : Poly = stack([note(36), note(38)])
track source = strike -> kit({
  lo: {source: marker(), midi_note: 36},
  hi: {source: hit(level = 70%), midi_note: 38, pan: 25%, gain_db: -3dB}
}) -> master
'''
    yield 'kit.compact', kit, ['source']
    expanded = kit.replace('gain_db: -3dB', 'gain_db: -3dB, fx: [fx.gain(-1dB)]')
    yield 'kit.expanded', expanded, ['source', 'source.hi', 'source.lo']


def sample_probes():
    # probe.wav starts at a nonzero peak and outlasts the key. Only the
    # unity insert changes: expanded pads use a zone attack and release,
    # while the compact pad starts and stops immediately.
    for mode, insert in [('compact', ''), ('expanded', ', fx: [fx.gain(0dB)]')]:
        score = ('part strike : Poly { score { | c4:s r:s r:e | } with gate(100%) }\n'
                 f'track source = strike -> kit({{hit: {{midi_note: 60, path: "probe.wav"{insert}}}}}) -> master\n')
        yield 'kit.sample_' + mode, score, ['source', 'source.hit'] if insert else ['source']

    # The closed hat must stop both open hats without cutting the crash.
    yield 'drums.choke', '''part strike : Poly = stack([note(46, 1beats), note(49, 1beats),
  note(46, 0.65beats).shift(0.125beats), note(42, 0.2beats).shift(0.25beats)])
track source = strike -> synth.drums() -> master
''', ['source']

    # The original 330 Hz sample continues beyond the entire release.
    # Fractional frame durations expose rounding and f32 ramp accumulation.
    yield 'sampler.envelope', '''part strike : Poly { score { | c4:e r:e | } with gate(100%) }
track source = strike -> sampler.zones([{path: "keys.wav", root: C4}],
  attack_ms = 17.3ms, release_s = 0.0937s, velocity_track = 0) -> master
''', ['source']

    # The second key is outside the map. It may not steal the first key's
    # release or its one-shot playback, even though there is one physical slot.
    for name, once in [('release', 'false'), ('one_shot', 'true')]:
        yield 'sampler.mono_' + name, f'''part strike : Mono {{ score {{ | c4:s d4:s r:e | }} with gate(100%) }}
track source = strike -> sampler.zones([{{path: "keys.wav", root: C4, lokey: C4, hikey: C4, one_shot: {once}}}],
  voice_mode = Mono, attack_ms = 0ms, release_s = 0.06s, velocity_track = 0) -> master
''', ['source']


def stress_probes():
    # Three octaves of the generated multitone span 55 Hz to 20 kHz.
    # The highest voice ends after 62.5 ms; the others cut off at 250 ms.
    # Keep the dry tap independent of the zone release test above.
    feed = '''part strike : Poly { score { | [c3 c4 c6]:e r:e | } with gate(100%) }
track feed = strike -> sampler.zones([{path: "probe.wav", root: C4}],
  attack_ms = 0ms, velocity_track = 0, gain_db = -9dB, release_s = 0s) -> '''
    low = 'fx.eq(mode = "low_shelf", frequency_hz = 70.3Hz, gain_db = -4.5dB, q = 0.73)'
    high = 'fx.eq(mode = "high_shelf", frequency_hz = 11987.3Hz, gain_db = 3.7dB, q = 0.81)'
    comp = 'fx.comp(threshold_db = -23.7dB, ratio = 4.3, attack_ms = 7.9ms, release_ms = 53.7ms)'
    effects = {
        'low_shelf': low,
        'high_shelf': high,
        'comp': comp,
        'shelves_comp': f'{low}, {high}, {comp}',
        'bitcrusher': 'fx.bitcrusher(bits = 9, downsample = 7, mix = 83.7%)',
        # At 44 grains/s the eleventh interval lands next to a frame
        # boundary. Fractional pitch also exercises negative ring positions.
        'granular': ('fx.granular(grain_ms = 83.7ms, density = 44, pitch_st = -7.3st, '
                     'spray = 0.12, mix = 73%)'),
        'freq_shift': 'fx.freq_shift(shift_hz = -137.3Hz, stereo_offset_hz = 21.7Hz, feedback = 0.19)',
        'sympathetic': 'fx.sympathetic(decay_s = 0.79s, damping = 0.42, gain_db = 7.3dB, mix = 85%)',
        'drive': ('fx.drive(mode = "tube", drive = 6.7, tone_hz = 4871.3Hz, asymmetry = 0.17, '
                  'oversample = 2, output_db = -3.3dB)'),
    }
    for name, effect in effects.items():
        yield 'stress.' + name, feed + f'wet\nbus wet = [{effect}] -> master\n', ['feed', 'bus_wet']
    # Slow rotation exposes a pole mismatch in the decaying Hilbert response.
    # Inspect the quiet tail directly, before any recursive EQ magnifies it.
    shift = 'fx.freq_shift(shift_hz = -1.125Hz, stereo_offset_hz = 0.25Hz, feedback = 0, mix = 1)'
    yield 'stress.shift_impulse', (FEED.replace('probe.wav', 'impulse.wav') + 'wet\n'
                                   f'bus wet = [{shift}] -> master\n'), ['feed', 'bus_wet']
    # Expose the reverb return separately so tail divergence can be traced
    # before and after the compressor, even if it is masked in the mix.
    room = 'fx.reverb(size = 0.87, feedback = 0.73, damping = 0.41, pre_delay_ms = 7.3ms, mix = 63%)'
    yield 'stress.reverb_comp', (feed + f'room\nbus room = [{room}] -> wet\n'
                                 f'bus wet = [{comp}] -> master\n'), ['feed', 'bus_room', 'bus_wet']

    # The hall clock freezes on wholly silent spans. The 336-frame prime
    # ends in a short block; in the second graph the hall input itself has
    # 96 leading frames before its transport starts inside a 240-frame prime.
    hall = 'bus wet = [fx.stage(spot_mix = 0, tree_mix = 0, outrigger_mix = 0, early_mix = 0, hall_mix = 1)] -> master\n'
    yield 'graph.stage_grid', (GATED + f'track feed = strike -> {PCM} -> wet\n' + hall +
                               'bus master = [fx.limiter(lookahead_ms = 7ms)]\n'), ['feed', 'bus_wet']
    yield 'graph.stage_lead', (FEED + '[fx.limiter(lookahead_ms = 2ms)] -> wet\n' + hall +
                               'bus master = [fx.limiter(lookahead_ms = 3ms)]\n'), ['feed', 'bus_wet']

    # A single ULP in the dry attack can be amplified by the recursive shelf.
    # Capture the source and the bus separately to locate the first difference.
    shelf = 'fx.eq(mode = "low_shelf", frequency_hz = 35Hz, gain_db = 6dB, q = 0.9)'
    for name, depth in [('sine', '0st'), ('vibrato', '0.18st')]:
        yield f'stress.studio_{name}', f'''part tones : Poly {{ score {{ | a1:q | }} with gate(100%) }}
track feed = tones -> synth.studio(waveform = "sine", vibrato_semitones = {depth}) -> wet
bus wet = [{shelf}] -> master
''', ['feed', 'bus_wet']
    for bank in ('stereo', 'filter', 'cascade'):
        yield f'stress.sfz_{bank}', f'''part strike : Poly {{ score {{ | c4:s r:e. | }} }}
track feed = strike -> sampler.sfz("{bank}.sfz", gain_db = -2.7dB) -> wet
bus wet = [{shelf}] -> master
''', ['feed', 'bus_wet']

    # An oversampled insert emits pre-ringing before its reported latency.
    # The receiving filter remembers the levels used during that interval.
    # Repeated allpasses invert the instantaneous dry/wet relation. Preserve
    # the rack output separately: the shelf amplifies a one-ULP mix difference.
    unit = 'fx.allpass(frequency_hz = 127Hz, stages = 12, feedback = 0.21, mix = 100%)'
    cascade = f'rack([[{unit}, {unit}, {unit}]], mix = 72%)'
    yield 'stress.rack_shelf', (feed + f'body\nbus body = [{cascade}] -> wet\n'
                                  f'bus wet = [{shelf}] -> master\n'), ['feed', 'bus_body', 'bus_wet']
    detector = '''rack([{devices: [fx.gain(-16dB), fx.gain()], gain: -3.7dB, pan: 27%}],
        mods = [{source: "env", target: "0.1.gain_db", base: -2dB, depth: 17dB,
                 attack: 3.7ms, release: 67.3ms}], mix = 86%, gain_db = 2.1dB)'''
    yield 'stress.rack_detector', feed + f'wet\nbus wet = [{detector}] -> master\n', ['feed', 'bus_wet']
    alignment = '''rack([[fx.gain(-4.3dB)], [fx.limiter(lookahead_ms = 4ms)]],
        mods = [{source: "square", target: "0.65535.mute", rate: 31Hz, depth: 1, phase: 37%},
                {source: "tri", target: "0.65535.pan", rate: 4.3Hz, depth: 45%}], mix = 81%)'''
    yield 'stress.rack_align', feed + f'wet\nbus wet = [{alignment}] -> master\n', ['feed', 'bus_wet']
    yield 'rack.chase', ('''part strike : Poly { score { | r:h r:q | c4:q | } with gate(100%) }
''' + f'track feed = strike -> {PCM} -> wet\n' +
        '''bus wet = [rack([[fx.gain()]], mods = [
            {source: "sine", target: "0.0.gain_db", rate: 3.17Hz, phase: 21%, base: -6dB, depth: 5.1dB}
        ])] -> master
'''), ['feed', 'bus_wet']
    amp = FEED + '[fx.amp_crunch(drive = 5)] -> '
    yield 'graph.fader_lead', (amp + 'wet @ -9dB\nautomate feed.gain_db = curve([[0, 3dB]])\n'
                                f'bus wet = [{shelf}] -> master\n'), ['feed', 'bus_wet']
    yield 'graph.send_lead', (amp + 'master, sends = {wet: -9dB}\n'
                               'automate feed.send.wet.gain_db = curve([[0, 3dB]])\n'
                               f'bus wet = [{shelf}] -> master\n'), ['feed', 'bus_wet']
    # Keep the convolution tap separate from its feedback-sensitive EQ.
    modal = 'fx.convolution(modal_ir([[440Hz, 1, 0.2, 0], [751Hz, 0.3, 0.08, 0.4]], taps = 1031))'
    yield 'stress.modal_shelf', (FEED + f'body\nbus body = [{modal}] -> wet\n'
                                  f'bus wet = [{shelf}] -> master\n'), ['feed', 'bus_body', 'bus_wet']


def probes():
    # Named expected taps are independent of what either CLI happened to write.
    # Each catalogue insert gets its own render and pre-insert stem. A
    # rejected device cannot suppress the other comparisons.
    yield 'dry', FEED + 'master\n', ['feed']
    for device, spec in kernels['EFFECTS'].items():
        effect = kernels['constructor'](device, spec, 0)
        score = FEED + f'wet\nbus wet = [{effect}.id("unit")] -> master\n'
        if device == 'fx.stutter':
            score += 'automate wet.unit.active = curve([[0beats, 0], [0.25beats, 1]], "step")\n'
        yield 'fx.bus_stereo' if device == 'bus.stereo' else device, score, ['feed', 'bus_wet']
    yield from stress_probes()
    yield from sample_probes()

    yield 'graph.pan', FEED + 'master, pan = -65%\n', ['feed']
    yield 'graph.send', (FEED + 'master, sends = {wet: -9dB}\n'
                         'bus wet = [fx.gain(-3dB)] -> master\n'), ['feed', 'bus_wet']
    yield 'graph.sidechain', FEED + 'wet\n' + KEY + COMP, ['feed', 'keyer', 'bus_wet']
    yield 'graph.automation', (FEED + 'wet\nbus wet = [fx.gain(-6dB).id("trim")] -> master\n'
                               'automate wet.trim.gain_db: -14dB -> 0dB linear\n'), ['feed', 'bus_wet']
    yield 'graph.mix', (FEED + 'wet, pan = -35%, sends = {space: -12dB}\n' + KEY + COMP +
                        'bus space = [fx.delay(time_s = 0.05s, feedback = 0.2, mix = 1)] -> master\n'
                        'automate wet.gain_db: -12dB -> -2dB linear\n'), ['feed', 'keyer', 'bus_wet', 'bus_space']
    yield 'patch.math', FEED + 'wet\n' + MATH, ['feed', 'bus_wet']
    yield 'patch.memory', GATED + MEMORY, ['source', 'bus_wet']
    yield from patch_probes()
    # At 48 kHz the cold origin (23808) falls after the third tremolo
    # turn and inside the 430–580 ms vibrato ramp on the same held tone.
    yield 'string.chase', '''part strike : Poly {
  score { | b4:h.@down@tremolo(16) | r:q | }
  with gate(132%)
  with vibrato(rate = 6Hz, depth = 32c, delay = 430ms)
}
track source = strike -> synth.string_instrument() -> master
''', ['source']
    # The pre-roll chases an already held key. The noise source belongs
    # to that NoteOn frame, not to the original note at frame zero.
    for family, instrument in [('wind', 'synth.woodwind(profile = "clarinet", seed = 431)'),
                               ('waveguide', 'synth.waveguide(excitation = "friction")')]:
        yield family + '.chase', ('''part strike : Poly {
  score { | b4:h. | r:q | }
  with gate(126%)
}
''' + f'track source = strike -> {instrument} -> master\n'), ['source']
    yield 'string.expression', '''part strike : Poly = note(D4, 0.8beats).express({
  expression: [[0, 0.42], [1, 0.84]], pressure: [[0, 0.31], [1, 0.92]],
  vibrato: [[0, 0.15], [1, 0.5]] })
track source = strike -> synth.string_instrument() -> master
''', ['source']
    yield 'sampler.transpose', ('part strike : Poly { score { | c4:s r:s d4:s r:s | } }\n'
                                'track source = strike -> sampler.zones([{path: "keys.wav", root: C4}], '
                                'attack_ms = 6ms, release_ms = 24ms) -> master\n'), ['source']
    variants = {'synth.studio': ('studio.sine', 'studio.square'),
                'synth.woodwind': ('wind.flute', 'wind.clarinet'),
                'synth.string_instrument': ('string.violin', 'string.viola'),
                'synth.kit': ('sampler.kit',), 'synth.drums': ('drums',),
                'synth.waveguide': ('waveguide.burst', 'waveguide.friction'),
                'vocal.synth': ('voice.see', 'voice.soo')}
    for device, spec in kernels['SOURCES'].items():
        for trial, name in enumerate(variants.get(device, (device,))):
            instrument = kernels['constructor'](device, spec, trial)
            part = PAIR if device in ('synth.woodwind', 'synth.string_instrument', 'synth.studio') else GATED
            if device == 'synth.drums':
                part = 'part strike : Poly { score { | c2:s r:s d2:s r:s | } }\n'
            elif device == 'vocal.synth':
                part = ('part strike : Vocal(voice = "builtin", mode = Melody) {\n'
                        '  score { | c4:e r:e | }\n'
                        f'  lyrics "{name.split(".")[1]}"\n}}\n')
            yield name, part + f'track source = strike -> {instrument} -> master\n', ['source']


class Engine:
    def __init__(self, binary, root):
        root.mkdir(mode=0o700)
        self.root = root
        self.exe = shutil.copy2(binary, root / binary.name)
        self.env = {'LC_ALL': 'C.UTF-8', 'PATH': os.defpath, 'MZ_VOCAL_BACKEND': 'builtin'}
        for key in ('HOME', 'TMPDIR', 'XDG_CACHE_HOME', 'XDG_CONFIG_HOME', 'XDG_DATA_HOME', 'XDG_RUNTIME_DIR'):
            directory = root / key
            directory.mkdir(mode=0o700)
            self.env[key] = str(directory)

    def export(self, name, assets, score, errors):
        cwd = self.root / name
        shutil.copytree(assets, cwd)
        preview = name.endswith('.chase')
        header = ('piece compat\nmeter 3/4, probe: 1/4\ntempo 120bpm\ntail 0s\nform lead:1 probe:1\n'
                  if preview else HEADER)
        if name == 'patch.final_release':
            header = 'piece compat\nmeter 1/4\ntempo 240bpm\ntail 0.25s\nform probe:1\n'
        (cwd / 'probe.mz').write_text(header + score, encoding='utf-8')
        files = {}
        for cmd, args in [('stems', ['--format', 'wav', '--buses', '-o', 'stems']),
                          ('render', ['--fresh', '-o', 'master.wav'])]:
            argv = [self.exe, cmd, 'probe.mz', '--no-daemon', '--sample-rate', str(RATE), '--bit-depth', '32', *args]
            if preview:
                argv.extend(['--section=probe', '--preview'])
            try:
                proc = subprocess.run(argv, cwd=cwd, env=self.env, stdin=subprocess.DEVNULL,
                                      capture_output=True, timeout=30)
            except (OSError, subprocess.TimeoutExpired) as e:
                errors.append(('failed', f'{self.root.name} {cmd}: {e}'))
                continue
            if proc.returncode:
                diagnostic = (proc.stderr or proc.stdout).decode(errors='replace').strip()
                unsupported = ('unsupported', 'not supported', 'unknown device', 'unknown parameter',
                               'unknown function', 'unknown or unsupported', 'unexpected argument')
                status = 'unsupported' if any(s in diagnostic.lower() for s in unsupported) else 'failed'
                errors.append((status, f'{self.root.name} {cmd} exit {proc.returncode}: {diagnostic[:1200]}'))
                continue
            if cmd == 'stems':
                files.update({p.stem: p for p in (cwd / 'stems').glob('*.wav')})
            else:
                files['render'] = cwd / 'master.wav'
        return files


def read_float(path):
    # mz uses WAVE_FORMAT_EXTENSIBLE; bmz also writes ordinary IEEE float
    # and a fact chunk. Neither payload has a fixed offset across encoders.
    data = path.read_bytes()
    if (data[:4] != b'RIFF' or data[8:12] != b'WAVE' or
            struct.unpack_from('<I', data, 4)[0] != len(data) - 8):
        raise ValueError('invalid RIFF/WAVE size or signature')
    pos = 12
    chunks = {}
    while pos < len(data):
        tag, size = struct.unpack_from('<4sI', data, pos)
        pos += 8
        if tag in chunks or pos + size > len(data):
            raise ValueError(f'duplicate or truncated {tag!r} chunk')
        chunks[tag] = memoryview(data)[pos:pos + size]
        pos += size + size % 2
    if pos != len(data) or b'fmt ' not in chunks or b'data' not in chunks:
        raise ValueError('incomplete WAV')
    fmt = chunks[b'fmt ']
    encoding, channels, rate, byte_rate, align, bits = struct.unpack_from('<HHIIHH', fmt)
    if encoding == 0xfffe:
        extension, valid, mask = struct.unpack_from('<HHI', fmt, 16)
        if (extension != 22 or valid != 32 or mask not in (0, 3) or
                fmt[24:40] != bytes.fromhex('0300000000001000800000aa00389b71')):
            raise ValueError('not extensible stereo float32')
    elif encoding != 3:
        raise ValueError(f'not IEEE float: format {encoding}')
    if (channels, rate, byte_rate, align, bits) != (2, RATE, RATE * 8, 8, 32):
        raise ValueError(f'wrong format: {channels}ch {rate}Hz {bits}bit {byte_rate}B/s align={align}')
    return np.frombuffer(chunks[b'data'], dtype='<f4').reshape(-1, 2)


def rms(x):
    return float(np.sqrt(np.mean(x * x)))


def levels(x):
    bad = np.flatnonzero(~np.isfinite(x))
    if bad.size:
        return {'nonfinite': int(bad.size), 'first_nonfinite': int(bad[0])}
    magnitude = np.abs(x)
    active = np.flatnonzero(magnitude > LIMITS['active'])
    return dict(peak=float(magnitude.max(initial=0)), rms=rms(x) if x.size else 0.0,
                onset=int(active[0]) if active.size else None,
                release=int(active[-1]) + 1 if active.size else None)


def residual(a, b):
    # Input is float64 for analysis only. b is the reference. On length
    # failure the reported residual describes just the unshifted common prefix.
    diff = a - b
    worst = int(np.argmax(np.abs(diff)))
    left, right = a - a.mean(), b - b.mean()
    denom = np.sqrt(np.sum(left * left) * np.sum(right * right))
    corr = float(np.sum(left * right) / denom) if denom else None
    starts = np.arange(0, len(a), WINDOW)
    counts = np.minimum(WINDOW, len(a) - starts)
    env_a = np.sqrt(np.add.reduceat(a * a, starts) / counts)
    env_b = np.sqrt(np.add.reduceat(b * b, starts) / counts)
    envelope = env_a - env_b
    block = int(np.argmax(np.abs(envelope)))
    # Full-band spectral convergence; no peak/energy matching of the FFTs.
    spec_a, spec_b = np.abs(np.fft.rfft(a)), np.abs(np.fft.rfft(b))
    energy = rms(spec_b)
    spectral = rms(spec_a - spec_b) / energy if energy else None
    return dict(frames=len(a), mean=float(diff.mean()), rms=rms(diff), signed_peak=float(diff[worst]),
                peak_frame=worst, correlation=corr, envelope_peak=float(envelope[block]),
                envelope_frame=int(starts[block]), spectral_error=spectral)


def compare(pcm):
    metrics = {'frames': {side: len(x) for side, x in pcm.items()}}
    issues = []
    for side, x in pcm.items():
        if len(x) != FRAMES:
            issues.append(f'{side} frames={len(x)} expected={FRAMES}')
    for index, channel in enumerate(('L', 'R')):
        samples = {side: x[:, index].astype(np.float64) for side, x in pcm.items()}
        stats = metrics[channel] = {side: levels(x) for side, x in samples.items()}
        for side, s in stats.items():
            if 'nonfinite' in s:
                issues.append(f'{channel} {side} nonfinite at {s["first_nonfinite"]}')
            elif s['onset'] is None:
                issues.append(f'{channel} {side} silent')
        if len(samples) != 2 or any('nonfinite' in s for s in stats.values()):
            continue
        n = min(metrics['frames'].values())
        if not n:
            continue
        for edge in ('onset', 'release'):
            a, b = stats['candidate'][edge], stats['reference'][edge]
            if a is not None and b is not None and abs(a - b) > LIMITS['edge_frames']:
                issues.append(f'{channel} {edge}')
        d = stats['residual'] = residual(samples['candidate'][:n], samples['reference'][:n])
        for key, limit in [('signed_peak', 'peak_error'), ('rms', 'rms_error'),
                           ('envelope_peak', 'envelope_error'), ('spectral_error', 'spectral_error')]:
            if d[key] is not None and abs(d[key]) > LIMITS[limit]:
                issues.append(f'{channel} {limit}')
        if d['correlation'] is None or d['correlation'] < LIMITS['correlation']:
            issues.append(f'{channel} correlation')
    return metrics, issues


def trial(name, score, taps, engines, assets, dry):
    errors = []
    paths = {side: engine.export(name, assets, score, errors) for side, engine in engines.items()}
    expected = taps + ['bus_master', 'render']
    extra = sorted(set().union(*paths.values()).difference(expected))
    measurements = {}
    for tap in expected + extra:
        pcm = {}
        if tap in extra:
            errors.append(('differing', f'unexpected stem {tap}'))
        for side, files in paths.items():
            if tap not in files or not files[tap].is_file():
                errors.append(('missing', f'{side} {tap}'))
                continue
            try:
                pcm[side] = read_float(files[tap])
            except (OSError, ValueError, struct.error) as exc:
                errors.append(('failed', f'{side} {tap}: {exc}'))
        metrics, issues = compare(pcm)
        if name in EXACT_PROBES and len(pcm) == 2 and not np.array_equal(pcm['candidate'], pcm['reference']):
            issues.append('nonzero sample residual')
        if name == 'patch.final_release':
            for side, x in pcm.items():
                # A truncated, padded or unreleased voice cannot pass simply
                # because both engines mishandle the same boundary.
                if len(x) == FRAMES and (np.max(np.abs(x[FRAMES // 2:])) < 0.01
                                        or np.max(np.abs(x[-WINDOW:])) > LIMITS['active']):
                    issues.append(f'{side} missing or unterminated post-form release')
        # Anchor the bypass in the generated input, independently of both
        # samplers. This also detects a common decoder/gain/attack regression.
        if name == 'dry' and tap == 'feed':
            for side, x in pcm.items():
                if len(x) == FRAMES and np.isfinite(x).all():
                    deviation = float(np.max(np.abs(x - dry[:, None])))
                    metrics.setdefault('input_peak_error', {})[side] = deviation
                    if deviation > LIMITS['peak_error']:
                        issues.append(f'{side} vs generated PCM')
        if issues:
            errors.append(('differing', f'{tap}: {", ".join(issues)}'))
        measurements[tap] = metrics

    # Report the earliest broken boundary, not a claim that every downstream
    # mismatch is an independent fault in the master or effect implementation.
    broken = {msg.split(':')[0] for kind, msg in errors if kind == 'differing'}
    if any(kind != 'differing' for kind, _ in errors):
        boundary = 'incomplete export'
    elif not errors:
        boundary = 'match'
    elif name.startswith('graph.'):
        boundary = 'graph: ' + name.split('.')[1]
    elif any(t in broken for t in taps if not t.startswith('bus_')):
        boundary = 'dry input' if 'feed' in taps else 'instrument/voice'
    elif any(t in broken for t in taps if t.startswith('bus_')):
        boundary = 'insert DSP or bus routing (dry matches)'
    else:
        boundary = 'master routing/export (upstream matches)'
    return dict(boundary=boundary, errors=errors, outputs=measurements)


def report(name, row, verbose):
    print(f'{name}: {row["boundary"]}')
    for kind, error in row['errors']:
        print(f'  {kind}: {error}')
    for tap, metrics in row['outputs'].items():
        if verbose or any(msg.startswith(tap + ':') for _, msg in row['errors']):
            print(f'  {tap} {json.dumps(metrics, allow_nan=False)}')


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('candidate', nargs='?')
    parser.add_argument('--reference', metavar='MZ')
    parser.add_argument('--family', action='append', default=[], help='name or group; comma-separated or repeated')
    parser.add_argument('--list', action='store_true', help='list selectable probe names without running a binary')
    presentation = parser.add_mutually_exclusive_group()
    presentation.add_argument('--json', action='store_true', help='one machine-readable report including every metric')
    presentation.add_argument('--verbose', action='store_true', help='also show matching channel measurements')
    args = parser.parse_args()
    cases = list(probes())
    filters = {f.strip() for group in args.family for f in group.split(',')}
    available = {part for name, _, _ in cases for part in (name, name.split('.')[0])}
    if filters - available:
        parser.error(f'unknown family {sorted(filters - available)}; see --list')
    selected = [(n, s, t) for n, s, t in cases if not filters or {n, n.split('.')[0]} & filters]
    if args.list:
        print('\n'.join(n for n, _, _ in selected))
        return 0
    binaries = {}
    for side in ('candidate', 'reference'):
        arg = getattr(args, side)
        exe = arg and shutil.which(arg)
        if not exe:
            parser.error(f'provide executable {side}: {arg!r}')
        binaries[side] = Path(exe).resolve()
    results = {}
    summary = {key: [] for key in ('tested', 'passed', 'missing', 'unsupported', 'differing', 'failed')}
    with tempfile.TemporaryDirectory(prefix='audio-compat-') as temp:
        root = Path(temp)
        engines = {side: Engine(path, root / side) for side, path in binaries.items()}
        if 'BMZ_PATCH_TUNING' in os.environ:
            engines['candidate'].env['BMZ_PATCH_TUNING'] = os.environ['BMZ_PATCH_TUNING']
        assets = root / 'assets'
        assets.mkdir()
        kernels['assets'](assets)
        dry = np.zeros(FRAMES)
        with wave.open(str(assets / 'probe.wav'), 'rb') as wav:
            mono = np.frombuffer(wav.readframes(wav.getnframes()), '<i2')
            dry[:len(mono)] = mono / 32768.0
        if any(name.startswith('stress.sfz_') for name, _, _ in selected):
            with wave.open(str(assets / 'stereo.wav'), 'wb') as wav:
                wav.setparams((2, 2, RATE, 0, 'NONE', 'not compressed'))
                wav.writeframes(np.column_stack((mono, np.roll(mono, 37))).astype('<i2', copy=False).tobytes())
            (assets / 'stereo.sfz').write_text(
                '<region> sample=stereo.wav pitch_keycenter=60 transpose=3 width=58.73 position=9.6 '
                'pan=-19.3 amp_random=1.6 ampeg_attack=0.0173 ampeg_decay=0.071 '
                'ampeg_sustain=69.3 ampeg_release=0.046\n', encoding='utf-8')
            (assets / 'filter.sfz').write_text(
                '<region> sample=stereo.wav pitch_keycenter=60 tune=7.64 pitch_veltrack=-17.3 '
                'cutoff=617.25 fil_veltrack=1596.3 resonance=4.22 '
                'fil2_type=hpf_1p cutoff2=112.4\n', encoding='utf-8')
            (assets / 'cascade.sfz').write_text(
                '<region> sample=stereo.wav pitch_keycenter=60 cutoff=3543.2 fil_type=lpf_4p '
                'fil_keycenter=56 fil_keytrack=32.3 resonance=4.7 eq1_freq=730.3 eq1_bw=1.4 eq1_gain=5.7 '
                'lfo01_freq=4.7 lfo01_wave=1 lfo01_cutoff=176.3\n', encoding='utf-8')
        for name, score, taps in selected:
            row = results[name] = trial(name, score, taps, engines, assets, dry)
            if any('residual' in m['L'] or 'residual' in m['R'] for m in row['outputs'].values()):
                summary['tested'].append(name)
            for kind in {kind for kind, _ in row['errors']} or {'passed'}:
                summary[kind].append(name)
            if not args.json:
                report(name, row, args.verbose)
            for engine in engines.values():
                shutil.rmtree(engine.root / name)
    if args.json:
        print(json.dumps(dict(rate=RATE, frames=FRAMES, window=WINDOW, limits=LIMITS,
                              patch_tuning=os.getenv('BMZ_PATCH_TUNING', 'smooth'),
                              summary=summary, probes=results), allow_nan=False))
    else:
        for key, names in summary.items():
            print(f'{key} ({len(names)}): {", ".join(names) or "-"}')
    return int(len(summary['passed']) != len(selected))


if __name__ == '__main__':
    raise SystemExit(main())
