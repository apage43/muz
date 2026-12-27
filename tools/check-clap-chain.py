#!/usr/bin/env python3
"""Replay a strict export through the shipped plugin, never through the render engine."""

from graphlib import TopologicalSorter
from hashlib import sha256
from math import ceil, floor, isfinite, log10
from pathlib import Path
import runpy
from struct import pack, unpack_from
import subprocess
import sys
import tempfile
import xml.etree.ElementTree as ET
from zipfile import ZipFile


handoff = runpy.run_path(str(Path(__file__).with_name('check-interchange.py')))
record = handoff['record']
ALIGNED = (512, 1024, 256)
IRREGULAR = (333, 1, 4096, 257, 1000)
TEMPO, RELEASE, ATTACK, VOLUME = range(4)  # replay.c point kind and same-frame order

CONTROLS = '''piece controls
form a:1
patch probe() : Instrument {
  node env = env.adsr(2ms, 10ms, 100%, 12ms)
  out stereo(osc.sine(note.freq) * env * 0.25)
}
track line = note(C4) -> probe() -> master
'''

# Two bars exercise a tempo boundary, overlapping releases, chord attacks and
# note-local expression. The second half-second after the form is not padding:
# the reed is still releasing through the inserts and the master compressor.
SCORE = '''piece chain
meter 4/4
tempo 110bpm, turn: 96bpm
key C major
form a:1 turn:1
tail 0.5s

patch reed(cutoff: Freq = 1.8kHz, drive: Ratio = 20%) : Instrument {
  node core = osc.saw(note.freq * detune(-6c))
  node edge = osc.square(note.freq, 40%)
  node flt = filter.svf_lp(core * 0.6 + edge * 0.3, cutoff, q = 0.9)
  node env = env.adsr(6ms, 90ms, 55%, 140ms)
  out stereo(tanh(flt * (1 + drive * 2.0)) * env * note.vel)
}
patch warmth(amount: Ratio = 30%) : Fx {
  out stereo(tanh(audio.in_l * (1 + amount)), tanh(audio.in_r * (1 + amount)))
}
part line : Poly {
  score { | c4:q e4:q@vel(60%) g4:e a4:e [c5 e5]:q | d4:h [f4 a4]:h | }
}
part pad : Poly = score {
  | [c3 g3 e4]:w | [d3 a3 f4]:h. r:q |
}.express({ volume: 0.625 })
track line_trk = line -> reed(cutoff = 2.4kHz, drive = 35%)
  -> [hp(90Hz), warmth(amount = 45%)] -> master @ -4dB, pan = -0.3
track pad_trk = pad -> synth.studio()
  -> [comp(thresh = -18dB, ratio = 3.0)] -> keys_bus @ -2dB, pan = 0.25
bus keys_bus = [hp(60Hz)] -> master @ -1.5dB
bus master = [comp(thresh = -10dB, ratio = 2.0)]
'''

# Assertions about coverage only. Routing, device order, state, clock and
# performance below are all obtained from the DAWProject, not these tuples.
CHAINS = {
    'line_trk': ('patch.reed', 'fx.hp', 'patch.warmth', 'bus.stereo'),
    'pad_trk': ('synth.studio', 'fx.comp', 'bus.stereo'),
    'keys_bus': ('bus.stereo', 'fx.hp', 'bus.stereo'),
    'master': ('bus.stereo', 'fx.comp', 'bus.stereo'),
}

FILES = '''piece native_files
meter 1/4
tempo 110bpm, turn: 96bpm
form a:1 turn:1
tail 0.5s
part probes : Poly = score { | c4:q | c4:q | }
track sfz_trk = probes -> sampler.sfz("program.sfz") -> [fx.convolution("impulse.wav")] -> master
track dir_trk = probes -> sampler.dir("bank") -> master
'''
FILE_CHAINS = {
    'sfz_trk': ('sampler.sfz', 'fx.convolution', 'bus.stereo'),
    'dir_trk': ('sampler.dir', 'bus.stereo'),
    'master': ('bus.stereo',),
}


def state(archive, element, instrument):
    assert element.tag == 'ClapPlugin' and element.attrib['loaded'] == 'true'
    assert element.attrib['deviceRole'] == ('instrument' if instrument else 'audioFX')
    state, = element.findall('State')
    path = state.attrib['path']
    data = archive.read(path)
    assert path == f'plugins/{sha256(data).hexdigest()}.clap-preset'
    magic, n = unpack_from('>4sI', data)
    ident = data[8:8 + n]
    role = b'instrument' if instrument else b'fx'
    assert magic == b'clap' and ident == element.attrib['deviceID'].encode() == b'com.plausiblyreliable.bmz.' + role
    chunk = data[8 + n:]
    magic, version, length = unpack_from('<4sII', chunk)
    assert (magic, version) == (b'MZDS', 2)
    kind = chunk[12:12 + length].decode()
    return kind, ident, chunk


def preset(archive, element, instrument):
    kind, ident, chunk = state(archive, element, instrument)
    return kind, pack('=I', len(ident)) + ident + pack('=I', len(chunk)) + chunk


def check_host(cli, plugin, checker):
    cli.score(CONTROLS)
    dest = cli.root / 'controls.dawproject'
    handoff['export'](cli, dest, '--strict')
    with ZipFile(dest) as archive:
        project = ET.fromstring(archive.read('project.xml'))
        voice, = project.findall('.//ClapPlugin[@deviceRole=\"instrument\"]')
        kind, _, chunk = state(archive, voice, True)
        assert kind == 'patch.probe'
    subprocess.run([checker, plugin], input=chunk, cwd=cli.root, env=cli.env, check=True, timeout=45)


def held(points):
    for p in points.findall('RealPoint'):
        assert p.attrib['interpolation'] == 'hold'
        yield float(p.attrib['time']), float(p.attrib['value'])


def performance(project, tracks, rate, expected_expressions):
    clock, = project.findall('Arrangement/TempoAutomation')
    tempo = list(held(clock))
    assert clock.attrib['unit'] == 'bpm' and tempo[0][0] == 0 and len(tempo) == 2
    assert tempo[1][0] > 0 and tempo[0][1] != tempo[1][1]

    def seconds(beat):
        total = 0.0
        for i, (start, bpm) in enumerate(tempo):
            if start >= beat:
                break
            stop = min(beat, tempo[i + 1][0]) if i + 1 < len(tempo) else beat
            total += (stop - start) * 60 / bpm
        return total

    def frame(beat):
        return floor(seconds(beat) * rate + 0.5)

    transport = [(frame(at), TEMPO, 0, 0, 0, bpm) for at, bpm in tempo]
    events = {name: transport.copy() for name in tracks}
    lanes, = project.findall('Arrangement/Lanes')
    assert lanes.attrib['timeUnit'] == 'beats'
    by_id = {t.attrib['id']: name for name, t in tracks.items()}
    ends = set()
    expressions = 0
    for lane in lanes.findall('Lanes'):
        name = by_id[lane.attrib['track']]
        clip, = lane.findall('Clips/Clip')
        assert float(clip.attrib['time']) == float(clip.attrib['playStart']) == 0
        ends.add(float(clip.attrib['duration']))
        for i, note in enumerate(clip.findall('Notes/Note')):
            start = float(note.attrib['time'])
            stop = start + float(note.attrib['duration'])
            address = i, int(note.attrib['channel']), int(note.attrib['key'])
            events[name].append((frame(start), ATTACK, *address, float(note.attrib['vel'])))
            events[name].append((frame(stop), RELEASE, *address, 0.0))
            for points in note.iter('Points'):
                assert points.find('Target').attrib['expression'] == 'gain' and points.attrib['unit'] == 'linear'
                expressions += 1
                for offset, value in held(points):
                    events[name].append((frame(start + offset), VOLUME, *address, value))
    assert expressions == len(project.findall('.//Points')) == expected_expressions
    end, = ends
    for points in events.values():
        points.sort(key=lambda p: p[:2])
    # Note edges use nearest frame, but a full render includes the last partial frame.
    return events, ceil(seconds(end) * rate)


def channels(archive, tracks, expected):
    strips = {name: t.find('Channel') for name, t in tracks.items()}
    by_id = {s.attrib['id']: name for name, s in strips.items()}
    assert len(by_id) == len(tracks) and tracks.keys() == expected.keys()
    inputs = {name: [] for name in tracks}
    gains, chains = {}, {}
    for name, strip in strips.items():
        assert strip.find('Mute').attrib['value'] == 'false' and strip.find('Sends') is None
        assert float(strip.find('Pan').attrib['value']) == 0.5  # native fader handles pan
        volume = strip.find('Volume')
        assert volume.attrib['unit'] == 'decibel'
        gains[name] = 10 ** (float(volume.attrib['value']) / 20)
        if strip.attrib['role'] == 'master':
            assert name == 'master' and 'destination' not in strip.attrib and gains[name] == 1
        else:
            inputs[by_id[strip.attrib['destination']]].append(name)
        instrument = tracks[name].attrib['contentType'] == 'notes'
        devices = [preset(archive, d, instrument and i == 0) for i, d in enumerate(strip.find('Devices'))]
        kinds, states = zip(*devices)
        assert kinds == expected[name], (name, kinds)
        chains[name] = pack('=I', len(states)) + b''.join(states)
    return inputs, gains, chains


def replay(cli, host, plugin, rate, frames, blocks, events, graph):
    inputs, gains, chains = graph
    schedule = pack('=3I', rate, frames, len(blocks)) + pack(f'={len(blocks)}I', *blocks)
    outputs = {}
    for name in TopologicalSorter(inputs).static_order():
        instrument = not inputs[name]
        points = events[name]
        assert instrument == any(p[1] == ATTACK for p in points)
        message = bytearray(schedule)
        message.extend(pack('=I', len(points)))
        for p in points:
            message.extend(pack('=IIihhd', *p))
        message.extend(pack('=I', instrument))
        if not instrument:
            # Only previously hosted taps feed a bus. Never route rendered stems
            # into the plugin, not even as a reference for an intermediate stage.
            mixed = memoryview(bytearray(8 * frames)).cast('f')
            for src in inputs[name]:
                gain = gains[src]
                for i, sample in enumerate(outputs[src].cast('f')):
                    mixed[i] += sample * gain
            message.extend(mixed.cast('B'))
        message.extend(chains[name])
        # A plugin host isn't launched from the score's folder.
        result = subprocess.run([host, plugin], cwd=cli.env['HOME'], env=cli.env, input=message,
                                capture_output=True, timeout=30)
        assert result.returncode == 0 and len(result.stdout) == frames * 8, (
            name, rate, blocks, result.returncode, len(result.stdout), result.stderr.decode(errors='replace'))
        outputs[name] = memoryview(result.stdout)
    return outputs


def compare(name, rate, blocks, end, actual, expected):
    label = name, rate, blocks
    for tap in (actual, expected):
        assert all(map(isfinite, tap.cast('f'))) and record['peak'](tap, 0, end) > 1e-4, label
        if name == 'master':
            assert record['peak'](tap, end) > 1e-4, ('silent tail', label)
    if blocks == ALIGNED:
        record['same'](actual[:8 * end], expected[:8 * end], label)
    residual = max(abs(a - b) for a, b in zip(actual.cast('f'), expected.cast('f'), strict=True))
    db = 20 * log10(residual) if residual else -float('inf')
    assert db < -120, (label, 'full signal including tail', db, 'dBFS')
    return db


def check_assets(cli, plugin, host):
    # Local, generated fixtures only. A DAWProject links rather than embeds
    # these assets; both the disclosure and the rendered result matter.
    runpy.run_path(str(Path(__file__).with_name('check-kernels.py')))['assets'](cli.root)
    cli.score(FILES)
    dest = cli.root / 'files.dawproject'
    issues, _ = handoff['export'](cli, dest)
    external = [p for code, p, level in issues if code == 'device.asset_external' and level == 'Approximated']
    assert len(external) == 3, issues
    with ZipFile(dest) as archive:
        project = ET.fromstring(archive.read('project.xml'))
        tracks = {t.attrib['name']: t for t in project.findall('Structure/Track')}
        graph = channels(archive, tracks, FILE_CHAINS)
    rate = 48000
    events, end = performance(project, tracks, rate, 0)
    receipt, taps = cli.export('files', '--buses', '--format=wav', '--fresh', '--no-daemon',
                               '--sample-rate=48000', '--block-size=256', stems=True, hz=rate, depth=32)
    outputs = replay(cli, host, plugin, rate, receipt['frames'], IRREGULAR, events, graph)
    for name, actual in outputs.items():
        expected = taps[('bus_master' if name == 'master' else name) + '.wav']
        assert record['peak'](actual, 0, end) > 1e-4, name
        record['same'](actual, expected, ('linked sample or impulse', name))
    print('CLAP assets: linked SFZ, sample directory and convolution match bitwise outside the score directory')


def qualify(cli, plugin, host):
    cli.score(SCORE)
    dest = cli.root / 'chain.dawproject'
    handoff['export'](cli, dest, '--strict')
    with ZipFile(dest) as archive:
        project = ET.fromstring(archive.read('project.xml'))
        assert not project.findall('.//Audio')
        tracks = {t.attrib['name']: t for t in project.findall('Structure/Track')}
        graph = channels(archive, tracks, CHAINS)
        inputs = graph[0]
        assert inputs['keys_bus'] == ['pad_trk'] and set(inputs['master']) == {'keys_bus', 'line_trk'}
    for rate in (44100, 48000):
        events, end = performance(project, tracks, rate, 6)
        receipt, taps = cli.export(f'stems-{rate}', '--buses', '--format=wav', '--fresh', '--no-daemon',
                                   f'--sample-rate={rate}', '--block-size=256', stems=True, hz=rate, depth=32)
        frames = receipt['frames']
        assert receipt['start'] == receipt['latency'] == 0 and frames - end == receipt['tail_frames'] == rate // 2
        for blocks in (ALIGNED, IRREGULAR):
            outputs = replay(cli, host, plugin, rate, frames, blocks, events, graph)
            peaks = []
            for name, actual in outputs.items():
                stem = ('' if tracks[name].attrib['contentType'] == 'notes' else 'bus_') + name + '.wav'
                peaks.append(compare(name, rate, blocks, end, actual, taps[stem]))
            mode = 'aligned, bitwise through form' if blocks == ALIGNED else 'irregular'
            print(f'CLAP chain: {rate} Hz {mode}: two stems, bus and master; peak residual {max(peaks):.2f} dBFS incl. tail')


if __name__ == '__main__':
    if not __debug__ or len(sys.argv) != 5:
        sys.exit('usage: python3 tools/check-clap-chain.py build/bmz build/BMZ.clap build/clap/check build/clap/replay')
    binary, plugin, checker, host = (Path(p).resolve(strict=True) for p in sys.argv[1:])
    with tempfile.TemporaryDirectory(prefix='bmz-host-') as directory:
        check_host(record['Cli'](Path(directory), binary), plugin, checker)
    with tempfile.TemporaryDirectory(prefix='bmz-chain-') as directory:
        qualify(record['Cli'](Path(directory), binary), plugin, host)
    with tempfile.TemporaryDirectory(prefix='bmz-assets-') as directory:
        check_assets(record['Cli'](Path(directory), binary), plugin, host)
