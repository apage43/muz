"""Qualify offline audio through the detached CLI: python3 tools/check-record.py build/bmz."""

import ctypes as c
from ctypes.util import find_library
from hashlib import sha256
import json
from math import isclose, isfinite
import os
from pathlib import Path
import shutil
import struct
import subprocess
import sys
import tempfile
import wave


LOW = ('--sample-rate=8000', '--block-size=127')
SECOND = ('--section=a#2',)


def wav(data, frames, hz, depth):
    assert data[:4] == b'RIFF' and data[8:12] == b'WAVE'
    assert struct.unpack_from('<I', data, 4)[0] == len(data) - 8
    chunks = {}
    offset = 12
    while offset < len(data):
        tag, size = struct.unpack_from('<4sI', data, offset)
        offset += 8
        assert tag not in chunks and offset + size <= len(data)
        chunks[tag] = memoryview(data)[offset:offset + size]
        offset += size + size % 2
    width = depth // 4  # bytes per stereo frame
    assert struct.unpack_from('<HHIIHH', chunks[b'fmt ']) == (
        3 if depth == 32 else 1, 2, hz, hz * width, width, depth)
    assert offset == len(data) and len(chunks[b'data']) == frames * width
    return chunks[b'data']


def unpack(path, frames, hz):
    # Read the float bit patterns through the codec itself, not the product's importer.
    lib = c.CDLL(find_library('wavpack') or 'libwavpack.so')
    lib.WavpackOpenFileInput.restype = c.c_void_p
    error = c.create_string_buffer(128)
    stream = c.c_void_p(lib.WavpackOpenFileInput(os.fsencode(path), error, 0, 0))
    assert stream, error.value
    try:
        assert lib.WavpackGetMode(stream) & 8  # MODE_FLOAT
        assert lib.WavpackGetNumChannels(stream) == 2 and lib.WavpackGetSampleRate(stream) == hz
        pcm = (c.c_int32 * (2 * (frames + 1)))()
        assert lib.WavpackUnpackSamples(stream, pcm, frames + 1) == frames
        assert lib.WavpackGetNumErrors(stream) == 0
        return memoryview(pcm).cast('B')[:frames * 8]
    finally:
        lib.WavpackCloseFile(stream)


class Cli:
    def __init__(self, root, binary):
        self.root = root
        self.exe = root / 'bmz'
        shutil.copy2(binary, self.exe)
        self.env = {'PATH': os.defpath, 'LC_ALL': 'C.UTF-8'}
        for key in ('HOME', 'XDG_CACHE_HOME', 'XDG_CONFIG_HOME', 'XDG_DATA_HOME', 'XDG_RUNTIME_DIR', 'TMPDIR'):
            path = root / key
            path.mkdir(mode=0o700)
            self.env[key] = str(path)

    def score(self, text):
        (self.root / 'song.mz').write_text(text, encoding='utf-8')

    def sample(self, name, pcm):
        with wave.open(str(self.root / name), 'wb') as f:
            f.setparams((1, 2, 8000, 0, 'NONE', 'not compressed'))
            f.writeframes(pcm)

    def run(self, command, *args, status=0, cold=False):
        cmd = [self.exe, command, 'song.mz', *args, '--json']
        env = self.env
        if cold:
            env = dict(env, XDG_CACHE_HOME=tempfile.mkdtemp(dir=self.root))
        p = subprocess.run(cmd, cwd=self.root, env=env, stdin=subprocess.DEVNULL,
                           capture_output=True, timeout=30)
        self.stderr = p.stderr
        if p.returncode != status:
            raise AssertionError((cmd, 'expected', status, 'got', p.returncode, p.stdout[:1500], p.stderr[:1500]))
        if status == 2:  # Usage diagnostics can precede JSON negotiation.
            assert p.stdout or p.stderr
            return
        result = json.loads(p.stdout)
        if status:
            assert result['error']['code'] == status and result['error']['message'], result
        return result

    def export(self, name, *args, stems=False, hz=8000, depth=32, cold=False):
        dest = self.root / (name if stems else name + '.wav')
        result = self.run('stems' if stems else 'render', '-o', dest, *args, cold=cold)
        assert result['channels'] == 2 and result['sample_rate'] == hz, result
        assert result['frames'] == result['end'] - result['start'] > 0, result
        assert result['preview'] == ('--preview' in args), result
        assert result['reviewable'] == (not result['review_reasons']), result
        if '--receipt' in args:
            assert json.loads(Path(str(dest) + '.receipt.json').read_bytes()) == result
        outputs = {}
        for item in result['files']:
            path = Path(item['path'])
            path = self.root / path
            assert (path.parent == dest if stems else path == dest), path
            assert path.name not in outputs
            raw = path.read_bytes()
            assert sha256(raw).hexdigest() == item['file_sha256'], path
            if path.suffix == '.wv':
                assert item['bit_depth'] == 32
                payload = unpack(path, result['frames'], hz)
            else:
                assert path.suffix == '.wav' and item['bit_depth'] == depth
                payload = wav(raw, result['frames'], hz, depth)
            if item['bit_depth'] == 32:
                assert sha256(payload).hexdigest() == item['pcm_sha256'], path
            outputs[path.name] = payload
        assert outputs and (not stems or set(outputs) == {p.name for p in dest.iterdir()}), dest
        return result, outputs if stems else outputs[dest.name]


def peak(pcm, start=0, end=None):
    samples = pcm.cast('f')[2 * start:None if end is None else 2 * end]
    return max(map(abs, samples))


def same(found, expected, label):
    assert len(found) == len(expected), (label, len(found), len(expected))
    if found != expected:
        at = next(i for i, (a, b) in enumerate(zip(found, expected)) if a != b)
        raise AssertionError((label, 'first differing frame/channel', at // 8, at // 4 % 2))


def sections(cli):
    # The earlier note's only audible echo starts 250 ms inside a#2. A new attack on
    # the held sample reads its quiet first three seconds, not the louder continuation.
    cli.sample('held.wav', b'\x00\x10' * 28000 + b'\x00\x30' * 40000)
    cli.score('''piece crossings
meter 4/4
tempo 120bpm
form a:1 b:1 a:1 c:1
tail 0.25s
track held = note(C4, 16beats) -> sampler.zones([{path: "held.wav", root: C4}], attack_ms = 0ms) -> dry, pan = -40%
track echoes = stack([note(G4, 0.5beats).shift(5beats), note(A4, 0.5beats).shift(12.75beats)])
  -> synth.studio(release_s = 0.03s) -> [fx.delay(time_s = 1.75s, feedback = 0, mix = 1)] -> group, pan = 50%
bus dry = -> group
bus group = [fx.gain(-3dB)] -> master
bus master = [fx.limiter(lookahead_ms = 5ms, ceiling_db = -6dB)]
automate group.gain_db: -4dB -> 0dB linear
check master: stem_null(< -100dB, scope = "a#2")
''')
    for hz, flags in ((48000, ()), (44100, ('--sample-rate=44100', '--block-size=127'))):
        def capture(name, *options, cold=False):
            name = f'{name}-{hz}'
            reports = []
            for stems in (False, True):
                mode = ('--buses', '--format=wav') if stems else ()
                report, audio = cli.export(name, *flags, *mode, *options, stems=stems, hz=hz, cold=cold)
                assert report['block_size'] == (127 if flags else 256)
                assert report['latency'] == (hz * 5 + 999) // 1000, report
                reports.append(report)
                if not stems:
                    master = audio
            assert {'held.wav', 'echoes.wav', 'bus_dry.wav', 'bus_group.wav'} <= audio.keys()
            return reports, dict(audio, master=master)

        full_report, full = capture('full')
        end = 8 * hz + hz // 4
        assert all(r['start'] == 0 and r['end'] == end and r['cache']['status'] == 'miss' for r in full_report), full_report
        assert peak(full['master'], 8 * hz) > 1e-4 and peak(full['echoes.wav'], 4 * hz, 5 * hz) > 1e-4
        assert full['master'].cast('f')[::2] != full['master'].cast('f')[1::2]
        for pcm in full.values():
            assert peak(pcm) > 1e-4 and all(map(isfinite, pcm.cast('f')))

        def compare(name, start, stop, *options, cold=False, cache=None):
            reports, outputs = capture(name, *options, cold=cold)
            assert outputs.keys() == full.keys()
            for r in reports:
                assert (r['start'], r['end']) == (start, stop), (name, r)
                if cache:
                    assert r['cache']['status'] == cache, (name, r)
                    assert r['exactness']['Exact']['from_checkpoint'] == (start if cache == 'hit' else None), r
            for key, pcm in outputs.items():
                same(pcm, full[key][8 * start:8 * stop], (name, hz, key))
            return reports

        cold = compare('cold', 4 * hz, 6 * hz, *SECOND, cold=True, cache='miss')
        assert b'exact replay from frame 0' in cli.stderr, cli.stderr
        warm = compare('warm', 4 * hz, 6 * hz, *SECOND, cache='hit')
        assert b'exact replay' not in cli.stderr, cli.stderr
        compare('span-cold', 150001, 250123, '--frames=150001:250123', cold=True, cache='miss')
        compare('span', 150001, 250123, '--frames=150001:250123', cache='hit')
        compare('last', 6 * hz, end, '--section=c', cache='hit')
        if hz != 48000:
            continue
        profiled = compare('profiled', 4 * hz, 6 * hz, *SECOND, '--profile', cache='bypass')
        assert b'omit --profile' in cli.stderr and b'192000 frames' in cli.stderr, cli.stderr
        for rendered in (cold[0], warm[0]):
            assert rendered['reviewable'] and not rendered['profiled'], rendered
        assert cold[0]['cache']['history_frames'] == 192000
        assert warm[0]['cache']['history_frames'] == 0
        assert profiled[0]['review_reasons'] == ['profile']
        assert set(profiled[1]['review_reasons']) == {'not_master', 'profile'}
        for r in profiled:
            assert r['profiled'] and not r['reviewable'] and r['cache']['history_frames'] == 192000
            assert r['cache']['reasons'] == ['profile'] and not r['cache']['stored']
            assert r['cache']['stems'] and all(s['status'] == 'bypass' and s['reasons'] == ['profile']
                                               for s in r['cache']['stems'])
        for report in full_report:
            key = report['cache']['key']
            assert len(key) == 64 and set(key) <= set('0123456789abcdef')
            path = cli.root / 'XDG_CACHE_HOME' / 'bmz' / 'checkpoints' / (key + '.bmzpcm')
            assert not path.is_symlink() and path.resolve().is_relative_to(cli.root)
            with path.open('r+b') as f:
                f.seek(path.stat().st_size // 2)
                value = f.read(1)[0]
                f.seek(-1, 1)
                f.write(bytes([value ^ 1]))
        compare('damaged', 192000, 288000, *SECOND, cache='damaged')
        reports, preview = capture('preview', *SECOND, '--preview')
        for r in reports:
            assert r['pre_roll_origin'] == 143872 and (r['start'], r['end']) == (192000, 288000), r
            assert 'approximate' in ' '.join(r['warnings']).lower() and 'Exact' not in r['exactness'], r
            assert r['cache']['history_frames'] == 192000 - 143872 and r['cache']['reasons'] == ['preview']
            assert 'preview' in r['review_reasons'] and not r['cache']['stored']
        ranges, audition = capture('audition', '--frames=192000:288000', '--preview')
        for r in ranges:
            assert r['pre_roll_origin'] == 143872 and r['preview'] and not r['reviewable'], r
            assert {'preview', 'frame_range'} <= set(r['review_reasons'])
        for key, pcm in audition.items():
            same(pcm, preview[key], ('preview selection', key))
        assert peak(preview['echoes.wav']) == 0
        assert 0 < peak(preview['held.wav']) < 0.5 * peak(full['held.wav'], 192000, 288000)
        assert preview['master'] != full['master'][192000 * 8:288000 * 8]
        rows = cli.run('check', *SECOND, '--reference=master=warm-48000.wav')
        assert any(r['gate_id'] == 'stem_null' and r['status'] == 'Passed' for r in rows), rows
        cli.run('check', '--audio', *SECOND, '--preview', status=2)
        for command in ('render', 'stems'):
            cli.run(command, '--preview', status=2)


def delivery(cli):
    cli.sample('hit.wav', struct.pack('<hh', 24576, -24576) + bytes(126))
    source = '''piece onset
meter 1/4
tempo 120bpm
form a:1
tail 0.125s
track hit = note(C4) -> sampler.zones([{path: "hit.wav", root: C4}], attack_ms = 0ms, velocity_track = 0) -> group
bus group = [fx.gain(12dB)] -> master
bus master = [fx.limiter(lookahead_ms = 7ms, ceiling_db = -6dB)]
'''
    cli.score(source)
    report, master = cli.export('onset', *LOW, '--receipt')
    assert report['latency'] == 56 and report['frames'] == 5000
    assert 0.1 < master.cast('f')[0] <= 0.502 and master.cast('f')[2] < -0.1
    assert peak(master, 2) == 0
    _, tiny = cli.export('tiny', '--sample-rate=8000', '--block-size=1', '--frames=0:73')
    same(tiny, master[:73 * 8], 'single-frame blocks')
    report, _ = cli.export('high', '--sample-rate=384000', '--frames=0:93', hz=384000)
    assert report['frames'] == 93 and report['latency'] == 2688
    for flag in ('--sample-rate=7999', '--sample-rate=384001', '--bit-depth=20', '--frames=2:2'):
        cli.run('render', flag, status=2)
    report, both = cli.export('both', *LOW, '--buses', '--bit-depth=16', stems=True, depth=16)
    assert {'hit.wav', 'hit.wv', 'bus_group.wav', 'bus_group.wv'} <= both.keys()
    assert any('W0354' in warning for warning in report['warnings']), report
    assert peak(both['bus_group.wv']) > 1
    assert set(both['hit.wav'].cast('h')[4:]) == {-1, 0, 1}, 'expected dither in digital silence'
    assert tuple(both['bus_group.wav'].cast('h')[:4]) == (32767, 32767, -32768, -32768)
    _, floats = cli.export('floats', *LOW, '--format=wav', '--only=hit,group', stems=True)
    for name in ('hit', 'bus_group'):
        same(floats[name + '.wav'], both[name + '.wv'], name + ' lossless WavPack')
    report, pcm24 = cli.export('integer', *LOW, '--bit-depth=24', '--tail=0', depth=24)
    assert set(report['review_reasons']) == {'sample_rate', 'block_size', 'bit_depth', 'tail_override'}
    assert report['frames'] == 4000 and report['pcm_sha256'] == sha256(master[:4000 * 8]).hexdigest()
    for i, x in enumerate(master.cast('f')[:4]):
        assert abs(int.from_bytes(pcm24[i * 3:i * 3 + 3], 'little', signed=True) - x * 8388608) <= 0.5
    assert not any(pcm24[12:])
    saved = cli.root / 'onset.wav'
    original = saved.read_bytes()
    cli.run('render', *LOW, '-o', saved, status=4)
    assert saved.read_bytes() == original
    dest = cli.root / 'collision'
    dest.mkdir()
    occupied = dest / 'bus_group.wv'
    occupied.write_bytes(b'preserve me')
    cli.run('stems', *LOW, '--buses', '-o', dest, status=4)
    assert list(dest.iterdir()) == [occupied] and occupied.read_bytes() == b'preserve me'
    cli.score(source + 'track missing = note(C4) -> sampler.zones([{path: "absent.wav"}]) -> master\n')
    cli.run('render', *LOW, '-o', 'failed.wav', '--receipt', status=4)
    assert not list(cli.root.glob('failed.wav*'))
    _, selected = cli.export('selected', *LOW, '--only=hit')
    same(selected, master, 'unselected missing device')


def routing(cli):
    cli.sample('level.wav', b'\x00\x60' * 20000)
    kit = '''piece pads
meter 4/4
tempo 120bpm
form a:1
tail 0s
track beat = stack([note(36, 3beats), note(38, 1beats).shift(1beats)]) -> kit({
  kick: {path: "level.wav", midi_note: 36, choke_group: 2, fx: [fx.gain(-3dB)], sends: {room: -6dB}},
  snare: {path: "level.wav", midi_note: 38, choke_group: 2, fx: [fx.gain(-9dB)]}
}) -> master
bus room = -> master
'''
    solo = 'note(C4, 3.5beats).shift(0.25beats) -> sampler.zones([{path: "level.wav", root: C4}], attack_ms = 0ms) -> duo'
    cli.score(kit + f'''track lead = {solo}
track layer = {solo}
bus duo = [comp(thresh = -40dB, ratio = 12, attack_ms = 1ms, release_ms = 15ms, sidechain = beat.kick)] -> master
bus master = [fx.limiter(ceiling_db = -12dB, lookahead_ms = 3ms)]
''')
    _, taps = cli.export('taps', *LOW, '--format=wav', '--only=beat.kick,beat.snare,room,duo,lead', stems=True)
    assert set(taps) == {'beat.kick.wav', 'beat.snare.wav', 'bus_room.wav', 'bus_duo.wav', 'lead.wav'}
    kick, snare = taps['beat.kick.wav'], taps['beat.snare.wav']
    assert peak(kick, 1000, 3000) > 0.01 and peak(kick, 5000) == 0
    assert peak(snare, 0, 3900) == 0 and peak(snare, 4200, 5500) > 0.01
    assert isclose(peak(taps['bus_room.wav']), peak(kick) * 10 ** (-6 / 20), rel_tol=1e-5)
    _, lead = cli.export('lead', *LOW, '--only=lead')
    _, duo = cli.export('duo', *LOW, '--only=lead', '--only=layer')
    assert peak(lead, 0, 900) == 0, 'sidechain-only key or its send leaked into the mix'
    assert 0 < peak(lead, 2000, 3000) < 0.4 * peak(lead, 9000, 10000), 'missing pad key'
    assert peak(taps['bus_duo.wav'], 9000, 10000) > peak(taps['lead.wav'], 9000, 10000) > peak(lead)
    assert peak(duo, 9000, 10000) < 1.1 * peak(lead, 9000, 10000), 'limiter bypassed'
    _, pad = cli.export('kick', *LOW, '--only=beat.kick')
    assert peak(pad) > 0 and peak(pad, 5000) == 0
    _, excerpt = cli.export('solo-span', *LOW, '--only=lead', '--frames=1111:7999')
    same(excerpt, lead[1111 * 8:7999 * 8], 'exact selected mix')
    simple = '''piece single
meter 1/4
tempo 120bpm
form a:1
tail 0s
track kit_line = note(36) -> kit({kick: {path: "level.wav", midi_note: 36}}) -> master
'''
    cli.score(simple)
    _, fast = cli.export('simple', *LOW)
    cli.score(simple.replace('midi_note: 36', 'midi_note: 36, fx: [fx.gain(0dB)]'))
    _, expanded = cli.export('expanded', *LOW)
    # Compact pads gate the raw sample. An inserted processor gives the pad
    # a zone player, with a 2 ms attack and 35 ms release. The gate is 92%.
    def f32(x):
        return c.c_float(x).value

    compact, zoned = fast.cast('f'), expanded.cast('f')
    assert len(compact) == len(zoned) == 2 * 4000
    level = 0.0
    for i in range(4000):
        level = min(1., (i + 1) / 16) if i < 3680 else max(0., f32(level - f32(1 / 280)))
        expected = f32(0.75 * f32(f32(0.8) * level))
        assert compact[2 * i] == compact[2 * i + 1] == (f32(0.6) if i < 3680 else 0.), i
        assert zoned[2 * i] == zoned[2 * i + 1] == expected, i
    # Mapped processors may legitimately share a short name. It becomes
    # ambiguous when a lane addresses that name without its rack path.
    racks = 'bus master = [rack([[gain().id("dup")]]).id("one"), rack([[gain().id("dup")]]).id("two")]\n'
    cli.score(simple + racks + 'automate master.one.dup.gain_db: -6dB -> -6dB\n')
    _, resolved = cli.export('named', *LOW)
    assert isclose(peak(resolved), peak(fast) * 10 ** (-6 / 20), rel_tol=1e-5)
    for invalid, code in [(racks + 'automate master.dup.gain_db: 0dB -> -6dB', 'E0305'),
                          ('bus master = [fx.gain().id("dup"), fx.gain().id("dup")]\n'
                           'automate master.dup.gain_db: 0dB -> -6dB', 'E0305'),
                          ('track bad = synth.studio() -> nowhere', 'E0320')]:
        cli.score(simple + invalid + '\n')
        assert code in json.dumps(cli.run('check', status=3))


def automation(cli):
    ramps = ['automate steady.gain_db in a#1: -12dB -> -6dB step',
             'automate steady.gain_db in a#2 [bars 1..2]: 0dB -> -12dB smooth']
    source = '''piece boundary
meter 1/4
tempo 120bpm
form a:1 a:1
tail 0.25s
track steady = note(C4, 2beats) -> sampler.zones([{path: "level.wav", root: C4, one_shot: true}], attack_ms = 0ms) -> fold
bus fold = [rack([[rack([[fx.gain().id("inner")]])], [fx.gain(-6dB).id("parallel")]])] -> master
automate fold.inner.gain_db = curve([[0beats, -12dB], [1beats, 0dB], [2beats, 0dB], [2.5beats, -12dB]], "linear")
mute steady during window(0.25beats, 0.6beats, ramp = 0beats, silent = true)
mute steady during window(0.5beats, 0.75beats, ramp = 0beats, silent = true)
'''
    def capture(name, order):
        cli.score(source + '\n'.join(order) + '\n')
        _, pcm = cli.export(name, *LOW, '--only=steady,fold', '--format=wav', stems=True)
        return pcm
    taps = capture('forward', ramps)
    back = capture('backward', reversed(ramps))
    for key in taps:
        same(back[key], taps[key], key + ' ramp order')
    dry = taps['steady.wav'].cast('f')[::2]
    wet = taps['bus_fold.wav'].cast('f')[::2]
    assert dry[999] > 0 and not any(dry[1000:3000]) and dry[3000] > 0
    assert isclose(dry[3999] / dry[4000], 10 ** (-12 / 20), rel_tol=1e-5), 'scheduled gain must not glide'
    # The schedule samples smoothstep every 10 ms, then interpolates
    # linearly. Frame 5000 is halfway between the 24% and 26% waypoints.
    midpoint = sum(t * t * (3 - 2 * t) for t in (0.24, 0.26)) / 2
    assert isclose(dry[5000] / dry[4000], 10 ** (-12 * midpoint / 20), rel_tol=1e-5)
    assert wet[3000] / dry[3000] > wet[0] / dry[0]
    assert wet[8000] > wet[9500] > 0 and dry[8000] == dry[9500], 'rack curve must advance through the tail'


def clock_and_space(cli):
    cli.sample('tick.wav', b'\x00\x60' + bytes(62))
    tick = 'sampler.zones([{path: "tick.wav", root: C4}], attack_ms = 0ms, velocity_track = 0)'
    cli.score(f'''piece clocked
meter 4/4
tempo 120bpm, b: ramp(120bpm -> 60bpm)
form a:1 b:1
tail 0s
part pulse = stack([note(C4, 0.25beats).shift(3.25beats), note(C4, 0.25beats).shift(5beats)])
track musical = pulse -> {tick} -> [fx.delay(time_s = 1beats, mix = 1, feedback = 0)] -> master
track fixed = pulse -> {tick} -> [fx.delay(time_s = 0.5s, mix = 1, feedback = 0)] -> master
track looped = pulse -> {tick} -> [fx.stutter(slice_s = 1beats)] -> master
automate looped.stutter.active in b: 1 -> 1 step
''')
    beats = cli.run('eval')['timeline']['bars'][1]['beats']
    _, audio = cli.export('time', *LOW, '--format=wav', stems=True)
    beat = round(8000 * beats[2]['start_s'])
    fixed = round(8000 * beats[1]['start_s']) + 4000
    assert beat > fixed + 100
    for name, hit, miss in [('musical', beat, fixed), ('fixed', fixed, beat)]:
        pcm = audio[name + '.wav']
        assert peak(pcm, hit - 2, hit + 3) > 0.1 and peak(pcm, miss - 2, miss + 3) == 0, name
    loop = audio['looped.wav']
    assert peak(loop, 16999, 17002) > 0.1
    for i in range(1, 5):
        at = 16000 + i * 4000
        same(loop[(at + 100) * 8:(at + 3800) * 8], loop[16100 * 8:19800 * 8], 'captured beat duration')

    cli.sample('ir.wav', bytes(2 * 97) + b'\x00\x40' + bytes(60))
    cli.score(f'''piece seating
meter 1/4
tempo 120bpm
pickup 0.5beats
form a:1
tail 0.25s
part strike in pickup = note(C4, 0.5beats)
track near = strike -> {tick} -> [fx.stage(stage_x = -0.8, spot_mix = 1, tree_mix = 0, outrigger_mix = 0, early_mix = 0)] -> hall
track far = strike -> {tick} -> [fx.stage(stage_x = 0.8, spot_mix = 0, tree_mix = 1, outrigger_mix = 0.5, early_mix = 0)] -> hall
bus hall = [fx.stage(spot_mix = 0, tree_mix = 0, outrigger_mix = 0, early_mix = 0, hall_mix = 1)] -> master
track recorded = strike -> {tick} -> [convolution("ir.wav")] -> master
track generated = strike -> {tick} -> [convolution(modal_ir([[440Hz, 1, 0.2, 0]], taps = 256))] -> master
''')
    _, room = cli.export('space', *LOW, '--buses', '--format=wav', stems=True)
    for name, side in [('near', 0), ('far', 1)]:
        pcm = room[name + '.wav'].cast('f')
        assert sum(x*x for x in pcm[side::2]) > sum(x*x for x in pcm[1-side::2]), name
    assert peak(room['recorded.wav'], 97, 98) > 0.1 and peak(room['recorded.wav'], 0, 96) < 1e-6
    assert peak(room['generated.wav'], 50, 200) > 1e-5
    hall = room['bus_hall.wav']
    assert peak(hall, 2000, 6000) > 1e-6
    report, after = cli.export('after', *LOW, '--only=hall', '--section=a', '--format=wav', stems=True)
    assert (report['start'], report['end']) == (2000, 8000)
    same(after['bus_hall.wav'], hall[2000 * 8:], 'pickup reaching through shared hall')


if __name__ == '__main__':
    if not __debug__ or len(sys.argv) != 2:
        raise SystemExit('usage: python3 tools/check-record.py build/bmz (assertions required)')
    binary = Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix='bmz-record-', dir='/tmp') as directory:
        cli = Cli(Path(directory), binary)
        sections(cli)
        delivery(cli)
        routing(cli)
        automation(cli)
        clock_and_space(cli)
        assert not list(cli.root.rglob('*.partial'))
        print('Recording passed: exact replay, damaged cache, preview, formats, routing, clocks and space')
