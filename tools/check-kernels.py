"""Qualify the native catalogue against exported audio: python3 tools/check-kernels.py build/bmz."""

from array import array
import json
from math import cos, hypot, isfinite, sin, sqrt, tau
import os
from pathlib import Path
import shutil
import struct
import subprocess
import sys
import tempfile
import wave


RATE = 48000
HEADER = '''meter 1/4
tempo 120bpm
tail 0s
form probe:1
'''

# One named control per paired trial, two values and any fixed arguments.
# No external recordings or sample packs. The extra kit pad must never answer C4.
SOURCES = {
    'synth.studio': ('waveform', '"sine"', '"square"', 'vibrato_semitones = 0st'),
    'synth.drums': ('gain_db', '-6dB', '-18dB', ''),
    'synth.waveguide': ('excitation', '"burst"', '"friction"', ''),
    'synth.string_instrument': ('family', '"violin"', '"viola"', 'vibrato_depth = 0c'),
    'synth.woodwind': ('profile', '"flute"', '"clarinet"', 'vibrato_depth = 0c'),
    'synth.kit': ('pan', '-85%', '85%', '{hit: {midi_note: 60, path: "hit.wav"}, '
                  'other: {midi_note: 61, path: "bank/tone_C4.wav"}}'),
    'sampler.clean_strat': ('sustain', '3%', '85%', 'decay_s = 80ms'),
    'sampler.sfz': ('attack_ms', '1ms', '180ms', '"program.sfz"'),
    'sampler.dir': ('gain_db', '0dB', '-12dB', '"bank"'),
    'sampler.zones': ('pan', '-85%', '85%', '[{path: "keys.wav", root: C4, key: C4}]'),
    # Sung stems use the phone renderer, not the live Studio oscillator bank.
    'vocal.synth': ('vibrato_depth', '0c', '150c', 'vibrato_delay = 0s, vibrato_rate = 10Hz'),
}

EFFECTS = {
    'bus.stereo': ('pan', '-85%', '85%', ''),
    'fx.gain': ('gain_linear', '25%', '75%', 'invert = true'),
    'fx.hp': ('cutoff_hz', '2200Hz', '400Hz', ''),
    'fx.lp': ('cutoff_hz', '400Hz', '2200Hz', ''),
    'fx.bp': ('cutoff_hz', '1kHz', '5kHz', 'q = 4'),
    'fx.eq': ('gain_db', '12dB', '-12dB', 'frequency_hz = 1kHz, q = 4'),
    'fx.dynamic_eq': ('threshold_db', '-48dB', '0dB', 'frequency_hz = 1kHz, max_cut_db = -15dB'),
    'fx.comp': ('threshold_db', '-38dB', '-15dB', 'ratio = 10'),
    'fx.limiter': ('ceiling_db', '-24dB', '-15dB', 'lookahead_ms = 3ms'),
    'fx.gate': ('threshold_db', '0dB', '-50dB', 'range_db = -36dB'),
    'fx.transient': ('attack', '12dB', '-12dB', ''),
    'fx.rack': ('gain_db', '0dB', '-6dB', '[[fx.gain(gain_linear = 25%)], [fx.gain(gain_linear = 50%)]]'),
    'fx.delay': ('time_s', '0.1beats', '0.2beats', 'mix = 100%, feedback = 0'),
    'fx.reverb': ('size', '0.6', '1.8', 'mix = 100%'),
    'fx.stage': ('stage_x', '-0.9', '0.9', 'hall_mix = 20%'),
    'fx.convolution': ('mix', '100%', '50%', '"impulse.wav"'),
    'fx.spring': ('boing', '0.1', '0.9', 'mix = 100%'),
    'fx.chorus': ('depth_ms', '2ms', '8ms', 'rate_hz = 4Hz, mix = 100%'),
    'fx.allpass': ('frequency_hz', '650Hz', '1800Hz', 'mix = 100%, feedback = 0'),
    'fx.pitch_shift': ('semitones', '12st', '-12st', 'window_ms = 40ms'),
    'fx.freq_shift': ('shift_hz', '100Hz', '-100Hz', ''),
    'fx.sympathetic': ('decay_s', '2s', '0.1s', 'mix = 100%, damping = 0'),
    'fx.granular': ('pitch_st', '12st', '-12st', 'grain_ms = 40ms, density = 50, spray = 0, mix = 100%'),
    'fx.stereo': ('haas_ms', '7ms', '13ms', ''),
    'fx.rotary': ('horn_depth', '1', '0.1', ''),
    'fx.amp_crunch': ('tone_hz', '600Hz', '6kHz', 'drive = 5'),
    'fx.drive': ('mode', '"tube"', '"fold"', 'drive = 9'),
    'fx.tape': ('wow_depth', '0', '1', 'wow_hz = 4Hz, hiss_db = -96dB'),
    'fx.bitcrusher': ('downsample', '8', '2', 'bits = 7'),
    'fx.envelope_filter': ('sensitivity', '0', '3', 'range_hz = 4kHz'),
    'fx.morph_filter': ('morph', '0%', '100%', 'cutoff_hz = 800Hz'),
    'fx.stutter': ('rate', '1', '0.5', 'slice_s = 0.094beats'),
}


class Cli:
    def __init__(self, binary, root):
        self.root = root
        self.exe = shutil.copy2(binary, root / 'bmz')
        self.env = {'LC_ALL': 'C.UTF-8', 'PATH': os.defpath}
        for key in ('HOME', 'XDG_CACHE_HOME', 'XDG_DATA_HOME', 'XDG_CONFIG_HOME', 'XDG_RUNTIME_DIR'):
            directory = root / key
            directory.mkdir(mode=0o700)
            self.env[key] = str(directory)

    def run(self, *args, status=0):
        result = subprocess.run([self.exe, *args], cwd=self.root, env=self.env, input=b'',
                                capture_output=True, timeout=30)
        if result.returncode != status:
            raise AssertionError((args, 'expected', status, 'got', result.returncode,
                                  result.stdout[:1200], result.stderr[:1200]))
        return result

    def data(self, *args):
        return json.loads(self.run(*args, '--json').stdout)

    def score(self, name, body):
        path = self.root / (name + '.mz')
        path.write_text(f'piece {name}\n{HEADER}{body}', encoding='utf-8')
        return path

    def stems(self, path, expected, buses=False):
        devices = self.data('eval', path)['topology']['devices']
        for owner, device in expected.items():
            kind = 'fx' if buses else 'instrument'
            ports = [d for d in devices if d['owner'] == owner and d['kind'] == kind
                     and (not buses or d['id'] == 'unit')]
            assert len(ports) == 1 and ports[0]['spec']['type_id'] == device, (owner, device, ports)
            if device in ('fx.delay', 'fx.stutter'):
                assert ports[0]['spec']['synced'], ports
        folder = self.root / path.stem
        self.run('stems', path, '--format', 'wav', '--out-dir', folder, '--block-size', '127',
                 *(['--buses'] if buses else []))
        prefix = 'bus_' if buses else ''
        return {device: pcm(folder / (prefix + owner + '.wav')) for owner, device in expected.items()}


def catalogue(cli):
    cases = SOURCES | EFFECTS
    rows = cli.data('devices', 'list')
    ids = [row['type_id'] for row in rows]
    assert len(ids) == len(set(ids)) and set(ids) == set(cases), (ids, set(cases) ^ set(ids))
    aliases = set()
    for row in rows:
        device = row['type_id']
        assert cli.data('devices', 'inspect', device) == row, device
        role = ('VocalSynth' if device == 'vocal.synth' else 'Instrument' if device in SOURCES
                else 'BusFx' if device == 'bus.stereo' else 'InsertFx')
        assert row['kind'] == 'builtin' and row['category'] == role, row
        assert row['audio_out_channels'] == 2 and row['audio_in_channels'] == (0 if device in SOURCES else 2), row
        assert row['sidechain_in_channels'] == (2 if device in ('fx.comp', 'fx.dynamic_eq') else 0), row
        for alias in row['aliases']:
            assert alias not in cases and alias not in aliases, (device, alias)
            aliases.add(alias)
        slots = set()
        for index, p in enumerate(row['params']):
            assert p['id'] not in slots and p['index'] == index, (device, p)
            assert isfinite(p['min']) and isfinite(p['max']) and p['min'] <= p['default_value'] <= p['max'], p
            slots.add(p['id'])
        if device == 'vocal.synth':
            assert {'resonance', 'waveform', 'cutoff_hz', 'vibrato_hz', 'vibrato_semitones'} <= slots, slots
        else:
            assert cases[device][0] in slots, (device, slots)
    assert cli.data('devices', 'inspect', 'flanger')['type_id'] == 'fx.chorus'
    cli.run('devices', 'inspect', 'fx.unknown', status=2)


def assets(root):
    def write(name, samples):
        values = array('h', (round(32767 * x) for x in samples))
        if sys.byteorder != 'little':
            values.byteswap()
        with wave.open(str(root / name), 'wb') as out:
            out.setparams((1, 2, RATE, 0, 'NONE', 'not compressed'))
            out.writeframes(values.tobytes())

    (root / 'bank').mkdir()
    for name, hz in [('bank/tone_C4.wav', 880), ('keys.wav', 330), ('hit.wav', 730)]:
        write(name, (0.5 * sin(tau * hz * n / RATE) for n in range(RATE // 2)))
    (root / 'program.sfz').write_text('#include "regions.sfz"\n', encoding='utf-8')
    (root / 'regions.sfz').write_text('<region> sample=bank/tone_C4.wav key=60 transpose=12\n', encoding='utf-8')
    # One dry excitation, then silence: a resonant low string plus two exact FFT bins.
    write('probe.wav', (sum(0.24 * cos(tau * f * n / RATE) for f in (110, 1000, 5000))
                        for n in range(RATE // 4)))
    # The second tap crosses several engine blocks and has opposite polarity.
    write('impulse.wav', [0.5] + [0] * 660 + [-0.25])


def pcm(path):
    data = path.read_bytes()
    assert data[:4] == b'RIFF' and data[8:16] == b'WAVEfmt ' and data[48:52] == b'data', path
    assert struct.unpack_from('<HHIIHH', data, 20) == (3, 2, RATE, RATE * 8, 8, 32), path
    assert len(data) == 56 + 4 * RATE and struct.unpack_from('<I', data, 52)[0] == 4 * RATE, path
    values = memoryview(data)[56:].cast('f')
    assert all(map(isfinite, values)) and max(map(abs, values)) > 1e-5, (path, 'silent or non-finite')
    return values


def rms(x):
    return sqrt(sum(y * y for y in x) / len(x))


def tone(x, hz, start=0.10):
    # Coherent amplitude over 100 ms of the left channel, beyond attack and filter startup.
    first = round(RATE * start)
    n = RATE // 10
    re = im = 0.0
    for i, y in enumerate(x[2 * first:2 * (first + n):2]):
        angle = tau * hz * i / RATE
        re += y * cos(angle)
        im += y * sin(angle)
    return 2 * hypot(re, im) / n


def audible_change(name, a, b):
    delta = sqrt(sum((x - y)**2 for x, y in zip(a, b)) / len(a))
    assert delta > 0.001 * max(rms(a), rms(b)), (name, 'no audible change', delta)


def scale(name, actual, dry, gain):
    error = max(abs(a - gain * b) for a, b in zip(actual, dry))
    assert error < 2e-6, (name, gain, error)


def balance(name, a, b):
    left, right = rms(a[::2]), rms(a[1::2])
    assert left > right * 1.2 and rms(b[1::2]) > rms(b[::2]) * 1.2, (name, left, right)


def constructor(device, case, trial):
    slot, a, b, fixed = case
    args = f'{slot} = {a if trial == 0 else b}'
    return f'{device}({fixed + ", " if fixed else ""}{args})'


def sources(cli, trial):
    text = '''part sung : Vocal(voice = "builtin", mode = Melody) {
  score { | c4:q | }
  lyrics "see"
}
part vowel : Vocal(voice = "builtin", mode = Melody) {
  score { | c4:q | }
  lyrics "soo"
}
'''
    owners = {}
    for device, case in SOURCES.items():
        owner = device.replace('.', '_')
        pattern = {'synth.drums': 'seq([note(36, 0.5beats), note(38, 0.5beats)])',
                   'vocal.synth': 'sung'}.get(device, 'note(C4, 1beats)')
        text += f'track {owner} = {pattern} -> {constructor(device, case, trial)} -> master\n'
        owners[owner] = device
    text += f'track second_vowel = vowel -> {constructor("vocal.synth", SOURCES["vocal.synth"], trial)} -> master\n'
    slot, a, b, fixed = SOURCES['vocal.synth']
    filtered = constructor('vocal.synth', (slot, a, b, fixed + ', resonance = 8'), trial)
    text += f'track live_filter = sung -> {filtered} -> master\n'
    path = cli.score('voices_a' if trial == 0 else 'voices_b', text)
    result = cli.stems(path, owners)
    audible_change('lyric formant', result['vocal.synth'], pcm(cli.root / path.stem / 'second_vowel.wav'))
    scale('live filter must not alter sung PCM', pcm(cli.root / path.stem / 'live_filter.wav'), result['vocal.synth'], 1)
    for device, hz in [('sampler.sfz', 1760), ('sampler.dir', 880), ('sampler.zones', 330), ('synth.kit', 730)]:
        x = result[device]
        assert tone(x, hz) > 0.5 * rms(x[::2]), (device, hz, 'wrong root/zone')
    return result


def effects(cli, trial):
    owners = {'wet_' + d.replace('.', '_'): d for d in EFFECTS}
    sends = ', '.join(owner + ': 0dB' for owner in owners)
    text = ('track feed = note(C4, 1beats) -> sampler.zones([{path: "probe.wav", root: C4}], '
            'attack_ms = 0ms, velocity_track = 0) -> master, sends = {' + sends + '}\n')
    for owner, device in owners.items():
        effect = constructor(device, EFFECTS[device], trial)
        text += f'bus {owner} = [{effect}.id("unit")] -> master\n'
    text += 'automate wet_fx_stutter.unit.active = curve([[0beats, 0], [0.25beats, 1]], "step")\n'
    path = cli.score('inserts_a' if trial == 0 else 'inserts_b', text)
    wet = cli.stems(path, owners, buses=True)
    dry = pcm(cli.root / path.stem / 'feed.wav')
    assert max(map(abs, dry[RATE // 2 + 64:])) < 1e-6, 'expected a silent second half'
    return wet, dry


def qualify_sources(cli):
    a, b = sources(cli, 0), sources(cli, 1)
    for device in SOURCES:
        audible_change(device, a[device], b[device])
    for device in ('sampler.dir', 'synth.drums'):
        scale(device, b[device], a[device], 10**(-12 / 20))
    for device in ('synth.kit', 'sampler.zones'):
        balance(device, a[device], b[device])
    assert rms(a['sampler.sfz'][:4800]) > 3 * rms(b['sampler.sfz'][:4800])
    assert rms(a['sampler.clean_strat'][24000:34000]) < 0.25 * rms(b['sampler.clean_strat'][24000:34000])
    assert tone(a['synth.studio'], 261.626) > 4 * tone(a['synth.studio'], 784.878)
    assert tone(b['synth.studio'], 784.878) > 0.1 * tone(b['synth.studio'], 261.626)
    # One full vibrato period after the fade-in: pitch modulation redistributes
    # energy away from the carrier. A changed noise seed alone must not pass.
    assert tone(a['vocal.synth'], 261.626, 0.25) > 1.5 * tone(b['vocal.synth'], 261.626, 0.25)
    drums = a['synth.drums']
    assert rms(drums[:4800]) > 0.001 and rms(drums[24000:28800]) > 0.001
    audible_change('kick vs snare', drums[:4800], drums[24000:28800])


def qualify_stutter(wet, dry, speed):
    # At 120 bpm the trigger is at 1/4 beat and the held slice is 0.094
    # beats. The seconds control is f32, but playback advances in f64:
    # 2255.9999227523804 frames, not an exact 2256-frame repeat.
    trigger = RATE // 8
    length = array('f', [0.094 / 2])[0] * RATE
    fade = 0.004 * RATE
    assert wet[:2 * trigger] == dry[:2 * trigger]

    def captured(position, channel):
        # Catmull-Rom interpolation of the dry tap as it was at trigger
        # time. The two lookahead samples cannot read later live input.
        i = int(position)
        t = position - i
        a, b, c, d = (dry[2 * k + channel] if 0 <= k < trigger else 0.
                      for k in range(i - 1, i + 3))
        return b + 0.5 * t * (c - a + t * (2*a - 5*b + 4*c - d + t * (3*(b - c) + d - a)))

    def expected():
        # Seek directly from absolute time, independent of the engine's
        # wrap counter and block boundaries. Include the Hann wrap splice.
        for frame in range(RATE // 4, RATE // 2):
            phase = (frame - trigger) * speed % length
            position = trigger - length + phase
            overlap = phase - (length - fade)
            weight = 0.5 * (1 - cos(tau * 0.5 * overlap / fade)) if overlap > 0 else 0.
            for channel in range(2):
                y = captured(position, channel)
                if weight:
                    y += weight * (captured(position - length, channel) - y)
                yield y

    scale(f'held loop at {speed}x', wet[RATE // 2:], expected(), 1)


def qualify_effects(cli):
    a, dry = effects(cli, 0)
    b, repeat = effects(cli, 1)
    assert dry == repeat, 'changing inserts changed the source tap'
    for device in EFFECTS:
        audible_change(device, a[device], b[device])
        audible_change(device + ' vs bypass', a[device], dry)
    for device in ('bus.stereo', 'fx.stage'):
        balance(device, a[device], b[device])
    scale('inverted gain', a['fx.gain'], dry, -0.25)
    scale('parallel branches', a['fx.rack'], dry, 0.75)
    assert tone(a['fx.hp'], 5000) > 10 * tone(a['fx.hp'], 110)
    assert tone(a['fx.lp'], 110) > 10 * tone(a['fx.lp'], 5000)
    assert tone(a['fx.bp'], 1000) > 5 * tone(a['fx.bp'], 5000)
    assert tone(a['fx.eq'], 1000) > 5 * tone(b['fx.eq'], 1000)
    assert tone(a['fx.dynamic_eq'], 1000) < 0.7 * tone(b['fx.dynamic_eq'], 1000)
    assert rms(a['fx.comp']) < 0.5 * rms(b['fx.comp'])
    assert rms(a['fx.gate']) < 0.05 * rms(b['fx.gate'])
    assert rms(a['fx.transient'][:1200]) > rms(b['fx.transient'][:1200])
    assert max(map(abs, a['fx.limiter'])) <= 10**(-24 / 20) + 1e-5
    for wet, frames in [(a, 2400), (b, 4800)]:
        echo = wet['fx.delay']
        assert max(map(abs, echo[:2 * frames])) < 1e-6
        scale('tempo delay', echo[2 * frames:], dry[:-2 * frames], 1)
    conv = a['fx.convolution']
    assert max(abs(y - (0.5 * dry[i] - (0.25 * dry[i - 1322] if i >= 1322 else 0)))
               for i, y in enumerate(conv)) < 2e-6, 'wrong impulse taps'
    for device in ('fx.spring', 'fx.reverb', 'fx.sympathetic', 'fx.stutter'):
        assert rms(a[device][28800:]) > 1e-6, (device, 'lost tail or capture')
    assert rms(a['fx.sympathetic'][28800:]) > 5 * rms(b['fx.sympathetic'][28800:])
    assert abs(rms(a['fx.allpass']) / rms(dry) - 1) < 0.01
    for device in ('fx.chorus', 'fx.stereo', 'fx.rotary'):
        audible_change(device + ' stereo image', a[device][::2], a[device][1::2])
    for device, up, down in [('fx.pitch_shift', 2000, 500), ('fx.freq_shift', 1100, 900)]:
        assert tone(a[device], up) > 5 * tone(a[device], 1000), device
        assert tone(b[device], down) > 5 * tone(b[device], 1000), device
    held = a['fx.bitcrusher'][::2]
    assert all(x == held[i - i % 8] for i, x in enumerate(held)), 'sample hold lost across tiles'
    assert tone(a['fx.amp_crunch'], 5000) < tone(b['fx.amp_crunch'], 5000)
    qualify_stutter(a['fx.stutter'], dry, 1)
    qualify_stutter(b['fx.stutter'], dry, 0.5)


PATCH = '''fn trim_sample(x, amount) = x * amount
patch pair(amount: Ratio = 25%) : Instrument {
  oversample(2)
  node bank = map([1, 2], fn(k) => osc.sine(note.freq * k))
  node body = trim_sample(sum(bank), amount)
  out stereo(body * env.adsr(2ms, 10ms, 100%, 12ms))
}
patch memory() : Fx {
  node echo = delay.read(13ms, max_s = 30ms)
  delay.write(echo, audio.in_l, feedback = 0.25, damping = 0)
  out stereo(audio.in_l, echo)
}
track voice = note(A4, 1beats) -> pair(amount = 18%) -> memory() -> master
'''


def patches(cli):
    path = cli.score('custom', PATCH)
    for name, block, flags in [('compiled', '127', []), ('interpreter', '7', ['--interpreted'])]:
        cli.run('render', path, '--fresh', '--block-size', block, '-o', name + '.wav', *flags)
    x = pcm(cli.root / 'compiled.wav')
    assert x.cast('B') == pcm(cli.root / 'interpreter.wav').cast('B'), 'backend/block disagreement'
    for hz in (440, 880):
        assert tone(x, hz) > 0.05, ('missing mapped oscillator', hz)
    assert rms(x[0:1100:2]) > 0.01 and max(map(abs, x[1:1100:2])) < 1e-6
    assert rms(x[1401:2200:2]) > 0.01, 'delay failed to return the written signal'
    for line, code in [('fx.hp(cutoff_hz = 20ms)', 'E0346'), ('fx.bitcrusher(bits = 25)', 'E0347'),
                       ('fx.drive(mode = "missing")', 'E0348')]:
        invalid = cli.score('invalid', f'track t = note(C4) -> synth.studio() -> {line} -> master\n')
        result = cli.run('eval', invalid, status=3)
        assert code.encode() in result.stderr, (line, result.stderr)


if __name__ == '__main__':
    if not __debug__ or len(sys.argv) != 2:
        raise SystemExit('usage: python3 tools/check-kernels.py build/bmz (assertions required)')
    with tempfile.TemporaryDirectory(prefix='bmz-kernels-', dir='/tmp') as directory:
        cli = Cli(Path(sys.argv[1]).resolve(strict=True), Path(directory))
        catalogue(cli)
        assets(cli.root)
        qualify_sources(cli)
        qualify_effects(cli)
        patches(cli)
        print(f'Native kernels passed: {len(SOURCES)} sources, {len(EFFECTS)} processors, '
              'compiled/interpreted instrument and stereo patch')
