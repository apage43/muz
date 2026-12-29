#!/usr/bin/env python3
"""Read the actual handoff files from a detached CLI: python3 tools/check-interchange.py build/bmz."""

from base64 import b64decode, b64encode
from hashlib import sha256
from io import BytesIO
import json
from math import isclose, isfinite
from pathlib import Path
import re
import runpy
import socket
import struct
import subprocess
import sys
import tempfile
import xml.etree.ElementTree as ET
from zipfile import ZipFile


record = runpy.run_path(str(Path(__file__).with_name('check-record.py')))
PPQ = 960_000
SMF = 30_000
SCORE = '''piece interchange
meter 4/4, b: 2/4
tempo 120bpm, b: 96bpm
key C major
form a:1 b:1
tail 0s
part line in a : Poly {
  score { | c4~:q c4:q c4:q@vel(75%)@cc(1,50%)@bend(-1st) e4:q@ks(24) | }
  with gate(100%)
}
part accents in b : Poly {
  score { | c3:e g3:e r:q | }
  with swing(60%), gate(75%)
}
track lead = line -> synth.studio(cutoff = 1800Hz) -> band @ -3dB, pan = -25%, sends = {room: -12dB}
track echo = accents -> synth.studio(cutoff = 1800Hz) -> master
bus band = -> master
bus room = [fx.gain(-6dB)] -> master
automate lead.instrument.cutoff_hz = curve([[0beats, 1800Hz], [2beats, 400Hz], [4beats, 1200Hz]], "step")
'''
SPINE = '''piece target
meter 4/4
tempo 120bpm
key C major
form a:1
tail 0s
'''


def run(cli, *args, status=0):
    p = subprocess.run([cli.exe, *args], cwd=cli.root, env=cli.env, stdin=subprocess.DEVNULL,
                       capture_output=True, text=True, timeout=30)
    ok = p.returncode == status if status is not None else 0 < p.returncode < 128
    assert ok and (not p.returncode or p.stderr or '--json' in args), (args, p.returncode, p.stdout[:1500], p.stderr[:1500])
    return p


def export(cli, dest, *flags, refused=False):
    args = ('dawproject', 'song.mz', '-o', dest, '--json', *flags)
    r = json.loads(run(cli, *args, status=1 if refused else 0).stdout)
    assert r['format'] == ('dawproject' if dest.suffix == '.dawproject' else 'midi'), r
    assert r['strict'] == ('--strict' in flags) and r['exported'] == (not refused), r
    blockers = [x for x in r['issues'] if x['severity'] != 'Exact']
    assert r['strict_blockers'] == blockers and r['passes_strict'] == (not blockers), r
    assert refused == bool(r['strict'] and blockers), r
    for key in ('issues', 'outside_format'):
        rows = [(x['code'], x['node_path'], x['severity']) for x in r[key]]
        assert len(rows) == len(set(rows)) and all(s in ('Exact', 'Approximated', 'Dropped') for _, _, s in rows), r
        r[key] = set(rows)
    return r['issues'], r['outside_format']


def native_state(archive, plugin):
    path = plugin.find('State').attrib['path']
    preset = archive.read(path)
    assert path == f'plugins/{sha256(preset).hexdigest()}.clap-preset'
    magic, size = struct.unpack_from('>4sI', preset)
    device = preset[8:8 + size].decode()
    role = 'instrument' if plugin.get('deviceRole') == 'instrument' else 'fx'
    assert magic == b'clap' and device == plugin.get('deviceID') == 'com.plausiblyreliable.bmz.' + role
    assert plugin.get('deviceName') == ('BMZ' if role == 'instrument' else 'BMZ FX')
    assert plugin.get('pluginVersion') == '0.1.0'
    prefix, comment = plugin.attrib['comment'].split(':', 1)
    chunk = preset[8 + size:]
    assert prefix == 'muz2-state' and b64decode(comment, validate=True) == chunk
    stream = BytesIO(chunk)

    def number(fmt):
        return struct.unpack('<' + fmt, stream.read(struct.calcsize('<' + fmt)))[0]

    def text():
        n = number('I')
        data = stream.read(n)
        assert len(data) == n
        return data.decode()

    assert stream.read(8) == b'MZDS\x02\x00\x00\x00'
    kind = text()
    params = [(number('H'), text(), number('f')) for _ in range(number('I'))]
    assert [i for i, _, _ in params] == sorted({i for i, _, _ in params})
    assert all(isfinite(v) for _, _, v in params)
    metadata = json.loads(text())
    assert {'voice_mode', 'patch', 'asset_path', 'param_specs'} <= metadata.keys()
    assert not stream.read()
    return kind, {name: value for _, name, value in params}, metadata


def points(lane):
    return [(float(p.get('time')), float(p.get('value')), p.get('interpolation')) for p in lane.findall('RealPoint')]


def bundle(cli, dest, accents):
    rendered, stems = cli.export('rendered', '--format=wav', '--no-daemon', '--fresh', stems=True, hz=48000)
    assert rendered['frames'] == 156000  # four beats at 120, then two at 96
    with ZipFile(dest) as z:
        assert z.testzip() is None and len(z.namelist()) == len(set(z.namelist()))
        meta, root = (ET.fromstring(z.read(name + '.xml')) for name in ('metadata', 'project'))
        assert meta.tag == 'MetaData' and meta.findtext('Title') == 'interchange'
        assert root.tag == 'Project' and root.get('version') == '1.0'
        assert meta.find('Application') is None
        app = root.find('Application')
        assert (app.get('name'), app.get('version')) == tuple(run(cli, '--version').stdout.split())
        ids = [e.get('id') for e in root.iter() if 'id' in e.attrib]
        assert len(ids) == len(set(ids)) and all(ids)
        links = {e.get('id'): e.tag for e in root.iter() if 'id' in e.attrib}
        for e in root.iter():
            for attr, targets in [('track', ('Track',)), ('destination', ('Channel',)),
                                  ('parameter', ('Tempo', 'TimeSignature', 'RealParameter', 'Volume'))]:
                if attr in e.attrib:
                    assert links[e.get(attr)] in targets, (e.tag, e.attrib)
        assert {e.get('path') for e in root.iter() if e.tag in ('State', 'File')} == set(z.namelist()) - {'project.xml', 'metadata.xml'}
        assert [(m.get('name'), float(m.get('time'))) for m in root.iter('Marker')] == [('a#1', 0), ('b#1', 4)]
        assert points(root.find('.//TempoAutomation')) == [(0, 120, 'hold'), (4, 96, 'hold')]
        assert [(float(p.get('time')), int(p.get('numerator')), int(p.get('denominator')))
                for p in root.iter('TimeSignaturePoint')] == [(0, 4, 4), (4, 2, 4)]
        tracks = {t.get('name'): t for t in root.findall('Structure/Track')}
        channels = {name: t.find('Channel') for name, t in tracks.items()}
        lanes = {t.get('track'): t for t in root.findall('.//Lanes[@track]')}
        lead = lanes[tracks['lead'].get('id')]
        notes = sorted((float(n.get('time')), int(n.get('key')), float(n.get('duration')), float(n.get('vel')))
                       for n in lead.iter('Note'))
        assert [n[:3] for n in notes] == [(0, 60, 2), (2, 60, 1), (3, 64, 1)] and notes[1][3] == .75, notes
        echo = lanes[tracks['echo'].get('id')]
        played = sorted((int(n.get('key')), float(n.get('time')), float(n.get('duration'))) for n in echo.iter('Note'))
        for (key, start, length), (pitch, on, off) in zip(played, accents, strict=True):
            assert key == pitch and abs(start - on) < 1 / PPQ and abs(start + length - off) < 1 / PPQ, played
        controls = {p.find('Target').get('expression'): p for p in lead.iter('Points')}
        cc = controls['channelController']
        assert cc.find('Target').get('controller') == '1' and points(cc) == [(2, .5, 'hold')]
        wheel = controls['pitchBend']
        assert wheel.get('unit') == 'normalized' and wheel.find('Target').get('channel') == '0'
        assert points(wheel) == [(0, .5, 'hold'), (2, .25, 'hold'), (3, .5, 'hold')]
        master = channels['master']
        assert master.get('role') == 'master' and 'destination' not in master.attrib
        assert channels['room'].get('role') == 'effect' and channels['band'].get('role') == 'submix'
        assert channels['band'].get('destination') == channels['room'].get('destination') == master.get('id')
        strip = channels['lead']
        assert strip.get('role') == 'regular' and strip.get('destination') == channels['band'].get('id')
        send, = strip.iter('Send')
        assert send.get('destination') == channels['room'].get('id') and send.get('type') == 'post'
        assert [p.tag for p in strip] == ['Devices', 'Mute', 'Pan', 'Sends', 'Volume']
        assert [p.tag for p in send] == ['Enable', 'Volume']
        assert send.find('Volume').get('unit') == 'decibel' and float(send.find('Volume').get('value')) == -12
        assert float(strip.find('Pan').get('value')) == .5 and float(strip.find('Volume').get('value')) == 0
        plugins = {p.get('name'): p for p in root.iter('ClapPlugin')}
        states = {name: native_state(z, plugin) for name, plugin in plugins.items()}
        kind, knobs, _ = states['lead.out']
        assert (kind, knobs['gain_db'], knobs['pan']) == ('bus.stereo', -3, -.25)
        kind, knobs, _ = states['lead.instrument']
        assert (kind, knobs['cutoff_hz']) == ('synth.studio', 1800)
        synth = plugins['lead.instrument']
        assert synth.find('State').get('path') == plugins['echo.instrument'].find('State').get('path')
        cutoff = synth.find(".//RealParameter[@parameterID='1']")
        lane, = [p for p in lead.iter('Points') if p.find('Target').get('parameter') == cutoff.get('id')]
        assert lane.get('unit') == cutoff.get('unit') == 'normalized'
        for (at, value, shape), (beat, hz) in zip(points(lane), [(0, 1800), (2, 400), (4, 1200)], strict=True):
            assert (at, shape) == (beat, 'hold') and isclose(value, (hz - 20) / 19980, abs_tol=1e-7)
        assert len(list(root.iter('Audio'))) == 2
        for name in ('lead', 'echo'):
            stem = tracks[name + '.stem']
            assert stem.find('Channel/Mute').get('value') == 'true'
            assert stem.find('Channel').get('destination') == master.get('id')
            audio, = lanes[stem.get('id')].iter('Audio')
            assert audio.get('timeUnit') == 'seconds' and float(audio.get('duration')) == 3.25
            assert (int(audio.get('channels')), int(audio.get('sampleRate'))) == (2, 48000)
            pcm = record['wav'](z.read(audio.find('File').get('path')), 156000, 48000, 32)
            assert record['peak'](pcm) > 1e-4 and pcm == stems[name + '.wav'], name


def vlq(stream):
    value = 0
    for _ in range(4):
        byte, = stream.read(1)
        value = value * 128 + (byte & 127)
        if byte < 128:
            return value
    raise AssertionError('overlong MIDI quantity')


def midi_chunks(raw):
    # Stream by ordinal: the conductor and a played track may share a title.
    stream = BytesIO(raw)
    header, length, fmt, count, division = struct.unpack('>4sIHHH', stream.read(14))
    assert (header, length, fmt, division) == (b'MThd', 6, 1, SMF)
    assert count > 0
    for _ in range(count):
        tag, size = struct.unpack('>4sI', stream.read(8))
        assert tag == b'MTrk'
        data = BytesIO(stream.read(size))
        tick, status, events = 0, None, []
        while data.tell() < size:
            tick += vlq(data)
            first, = data.read(1)
            if first == 255:
                status = None
                kind, = data.read(1)
                n = vlq(data)
                body = data.read(n)
                assert len(body) == n
                events.append((tick, 255, kind, body))
            else:
                if first >= 128:
                    status = first
                else:
                    data.seek(-1, 1)  # running status
                assert status is not None and 128 <= status < 240
                n = 1 if status >> 4 in (12, 13) else 2
                msg = data.read(n)
                assert len(msg) == n and max(msg) < 128
                events.append((tick, status, *msg))
        assert events and events[-1][1:] == (255, 47, b'')
        assert not any(e[1:3] == (255, 47) for e in events[:-1])
        yield events
    assert not stream.read()


def midi_tracks(dest):
    tracks = {}
    for events in midi_chunks(dest.read_bytes()):
        name, = [e[3].decode() for e in events if e[:3] == (0, 255, 3)]
        assert name not in tracks
        tracks[name] = events
    return tracks


def conductor_title(cli):
    root = cli.root / 'ensemble'
    root.mkdir()
    spine = root / 'spine.mz'
    score = 'form a:1\npart line = note(C4)\ntrack lead = line -> synth.studio() -> master\n'
    for explicit in (False, True):
        spine.write_text(('piece named\n' if explicit else '') + score)
        for target, fallback in ((spine, 'spine'), (root, 'ensemble')):
            dest = cli.root / f'title-{fallback}-{explicit}.mid'
            run(cli, 'dawproject', target, '-o', dest)
            assert list(midi_tracks(dest)) == ['named' if explicit else fallback, 'lead']


def sequence(dest, accents):
    tracks = midi_tracks(dest)
    assert set(tracks) == {'interchange', 'lead', 'echo'} and next(iter(tracks)) == 'interchange'
    conductor = tracks['interchange']
    assert [(t, int.from_bytes(v, 'big')) for t, op, k, v in conductor if (op, k) == (255, 81)] == [(0, 500000), (120000, 625000)]
    assert [(t, v) for t, op, k, v in conductor if (op, k) == (255, 88)] == [(0, bytes([4, 2, 24, 8])), (120000, bytes([2, 2, 24, 8]))]
    lead = [e for e in tracks['lead'] if e[1] != 255]
    channel, = {e[1] & 15 for e in lead}
    lead = [(t, op >> 4, a, b) for t, op, a, b in lead]
    assert lead[:6] == [(0, 11, k, v) for k, v in [(101, 0), (100, 0), (6, 2), (38, 0), (101, 127), (100, 127)]]
    assert [(t, op, key) for t, op, key, _ in lead if op in (8, 9)] == [
        (0, 9, 60), (60000, 8, 60), (60000, 9, 60), (90000, 8, 60), (90000, 9, 64), (120000, 8, 64)], lead
    # Controls precede the release, but CC88 belongs immediately to the next attack.
    boundary = [e[1:] for e in lead if e[0] == 60000]
    assert sorted(boundary[:2]) == [(11, 1, 64), (14, 0, 32)]
    assert boundary[2:] == [(8, 60, 0), (11, 88, 127), (9, 60, 95)], boundary
    echo = [e for e in tracks['echo'] if e[1] >> 4 in (8, 9)]
    assert all(op & 15 != channel for _, op, *_ in echo)
    expected = [(beat, kind, key) for key, on, off in accents for beat, kind in [(on, 9), (off, 8)]]
    for (t, op, k, _), (beat, kind, key) in zip(echo, expected, strict=True):
        assert (op >> 4, k) == (kind, key) and abs(t / SMF - beat) * .625 <= 1 / 48000, echo


def exports(cli):
    cli.score(SCORE)
    tones = cli.run('eval')['performed']['accents']['tones']
    accents = [(t['pitch_midi'], 4 + (t['onset_s'] - 2) / .625, 4 + (t['release_s'] - 2) / .625) for t in tones]
    assert [k for k, _, _ in accents] == [48, 55] and accents[1][1] > 4.5, accents
    for suffix in ('mid', 'dawproject'):
        dest = cli.root / 'out' / ('mix.' + suffix)
        flags = ('--stems',) if suffix == 'dawproject' else ()
        issues, outside = export(cli, dest, *flags)
        assert {('gesture.keyswitch', 'line', 'Dropped'), ('gesture.cc_quantized', 'line', 'Approximated')} <= issues, issues
        if flags:
            assert ('device.muz2_state', 'lead.instrument', 'Exact') in issues and not outside
            bundle(cli, dest, accents)
        else:
            assert ('automation.not_midi', 'lead.instrument.cutoff_hz', 'Dropped') in outside
            sequence(dest, accents)
        before = dest.read_bytes()
        assert export(cli, dest, '--strict', refused=True) == (issues, outside)
        assert dest.read_bytes() == before
        if not flags:
            run(cli, 'dawproject', 'song.mz', '--stems', '-o', dest, status=None)
            assert dest.read_bytes() == before
    # A failed rename must not leave a partial sibling or disturb the destination.
    blocked = dest.parent / 'blocked.mid'
    blocked.mkdir()
    (blocked / 'keep').write_bytes(b'original')
    siblings = set(blocked.parent.iterdir())
    run(cli, 'dawproject', 'song.mz', '-o', blocked, status=None)
    assert set(blocked.parent.iterdir()) == siblings and (blocked / 'keep').read_bytes() == b'original'

    motif = 'part phrase = note(C4, 1beats, gate = 1.0).shift(0.00005beats)\n'
    routed = SPINE + motif + 'track lead = phrase -> synth.studio() -> master @ -3dB\n'
    dest = cli.root / 'strict.midi'
    cli.score(routed)
    issues, outside = export(cli, dest, '--strict')
    assert not issues and ('graph.instrument', 'lead.instrument', 'Dropped') in outside
    assert any(t == 2 and op >> 4 == 9 for t, op, *_ in midi_tracks(dest)['lead'])
    plain = dest.with_suffix('.dawproject')
    export(cli, plain, '--strict')
    with ZipFile(plain) as z:
        assert not any(p.startswith('audio/') for p in z.namelist())
        assert ET.fromstring(z.read('project.xml')).find('.//Note').get('key') == '60'
    # Half an SMF tick is below one sample at 120 bpm, but exceeds it at 30.
    cli.score(routed.replace('120bpm', '30bpm'))
    issues, _ = export(cli, dest, '--strict', refused=True)
    assert ('timing.quantized', 'phrase', 'Approximated') in issues, issues
    cli.score(SPINE + motif + ''.join(f'track voice{i:02} = phrase -> synth.studio() -> master\n' for i in range(16)))
    issues, _ = export(cli, dest)
    assert ('channel.shared_midi_channel', 'voice15', 'Approximated') in issues
    channels = [op & 15 for track in midi_tracks(dest).values() for _, op, *_ in track if op >> 4 == 9]
    assert channels == [*range(9), *range(10, 16), 0], channels


def controller_range(cli):
    dest = cli.root / 'sensitivity.mid'
    selection = SPINE + '''part line : Poly {
  score { | c4:q@cc(101,0%) d4:q@cc(100,0%) e4:q@cc(6,0%) f4:q@bend(1st) | }
  with gate(50%)
}
track lead = line -> synth.studio() -> master
'''
    # NRPN data entry cannot overwrite our RPN 0 setup.
    cli.score(selection.replace('cc(101,', 'cc(99,').replace('cc(100,', 'cc(98,'))
    export(cli, dest, '--strict')
    before = dest.read_bytes()
    cli.score(selection)
    issues, _ = export(cli, dest, '--strict', refused=True)
    assert ('gesture.cc_reserved', 'line', 'Approximated') in issues and dest.read_bytes() == before
    export(cli, dest)
    events = midi_tracks(dest)['lead']
    assert (2 * SMF, 0xb0, 6, 0) in events and (3 * SMF, 0xe0, 0, 96) in events


def switches(cli):
    dest = cli.root / 'switch.dawproject'
    registry = cli.root / 'plugins.json'
    config = {'path': 'Missing.clap', 'class': 'org.example.voice'}
    transient = ('part line = stack(note(C4, 1beats, gate = 1.0), '
                 'cc_pattern([ks_event(0,0), ks_event(127,0), ks_event(0,0.001), ks_event(24,4)]))\n')
    latched = 'part line : Poly { score { | c4:q@ks(24) d4:q@ks(24) e4:q@ks(25) r:q | } }\n'

    def read(part, settings, grade, override=''):
        registry.write_text(json.dumps({'guest': settings}))
        cli.score(SPINE + part + f'track lead = line -> clap("guest"{override}) -> master\n')
        report = export(cli, dest)
        assert ('gesture.keyswitch', 'line', grade) in report[0], report
        before = dest.read_bytes()
        assert export(cli, dest, '--strict', refused=True) == report and dest.read_bytes() == before
        with ZipFile(dest) as archive:
            root = ET.fromstring(archive.read('project.xml'))
        clip, = root.iter('Clip')
        notes = [(int(n.get('key')), float(n.get('time')), float(n.get('duration'))) for n in clip.iter('Note')]
        assert all(at + length <= float(clip.get('duration')) + 1e-9 for _, at, length in notes)
        return notes

    notes = read(transient, config, 'Approximated')
    assert [(k, at) for k, at, _ in notes] == [(0, 0), (127, 0), (60, 0), (0, .001), (24, 4)], notes
    for (_, _, length), expected in zip(notes, [.001, 64 / 24000, 1, 64 / 24000, 64 / 24000], strict=True):
        assert isclose(length, expected, abs_tol=1 / PPQ), notes
    notes = read(latched, {**config, 'keyswitch_mode': 'latched'}, 'Approximated')
    assert [(k, at) for k, at, _ in notes] == [(24, 0), (60, 0), (62, 1), (25, 2), (64, 2)], notes
    assert [length for key, _, length in notes if key < 60] == [2, 2]
    assert read(latched, config, 'Approximated', ', keyswitch_mode = "LaTcHeD"') == notes
    for settings in ({'path': 'Missing.clap'}, {**config, 'state': 'unavailable.state'}):
        assert read(transient, settings, 'Dropped') == [(60, 0, 1)]
    collision = 'part line = stack(note(C4, 1beats, gate = 1.0), cc_pattern([ks_event(60,0.5)]))\n'
    assert read(collision, config, 'Dropped') == [(60, 0, 1)]
    near = 'part line = stack(note(C4, 1beats, gate = 1.0).shift(0.001beats), cc_pattern([ks_event(60,0)]))\n'
    assert read(near, config, 'Dropped') == [(60, .001, 1)]
    sticky = read(transient, {**config, 'keyswitch_mode': 'latched'}, 'Approximated')
    assert sticky[-1][0:2] == (24, 4) and sticky[-1][2] >= 1 / 24000 - 1 / PPQ


def returns_and_wheel(cli):
    dest = cli.root / 'wheel.dawproject'
    phrase = SPINE + '''part line : Poly {
  score { | c4:q@bend(-1st) r:q g4:q@bend(1st) r:q | }
  with gate(50%)
}
'''
    routing = '''track lead = line -> synth.studio() -> master, sends = {wet: -9dB}
track direct = note(E4) -> synth.studio() -> wet
bus wet = -> master
'''
    cli.score(phrase + routing)
    export(cli, dest, '--strict')
    with ZipFile(dest) as z:
        root = ET.fromstring(z.read('project.xml'))
    channels = {t.get('name'): t.find('Channel') for t in root.findall('Structure/Track')}
    wet = channels['wet']
    assert wet.get('role') == 'effect' and channels['direct'].get('destination') == wet.get('id')
    send, = channels['lead'].iter('Send')
    assert send.get('destination') == wet.get('id') and send.get('type') == 'post'
    assert float(send.find('Volume').get('value')) == -9

    def approximate(source):
        cli.score(source)
        before = dest.read_bytes()
        report = export(cli, dest, '--strict', refused=True)
        assert dest.read_bytes() == before and export(cli, dest) == report
        with ZipFile(dest) as z:
            return report[0], ET.fromstring(z.read('project.xml')), ET.fromstring(z.read('metadata.xml'))

    pre = routing.replace('wet: -9dB', 'wet: {gain: -9dB, pre: true}')
    issues, root, _ = approximate(phrase + pre)
    assert ('edge.pre_fader', 'lead.send.wet', 'Approximated') in issues, issues
    assert root.find('.//Send').get('type') == 'pre'
    assert root.find(".//Track[@name='wet']/Channel").get('role') == 'effect'

    issues, root, meta = approximate(phrase + '''track direct = note(E4) -> synth.studio() -> master
track lead = line -> synth.studio() -> [fx.comp(sidechain = direct @ -9.25dB), fx.comp(sidechain = direct)] -> master
''')
    assert root.find('.//Send') is None
    reconnect = root.find(".//Track[@name='lead']").get('comment')
    for index, gain in enumerate(('-9.25 dB', '0 dB'), 1):
        stage = f'lead.comp#{index}'
        assert ('edge.sidechain', 'direct.out->' + stage, 'Dropped') in issues, issues
        line, = [line for line in reconnect.splitlines() if stage in line]
        assert line in meta.findtext('Comment') and all(s in line for s in ('direct.out', 'post-fader', gain, 'sidechain'))

    issues, root, _ = approximate(phrase + routing + 'automate lead.send.wet: -12dB -> -3dB linear\n')
    assert ('automation.host_smoothed', 'lead.send.wet', 'Approximated') in issues, issues
    assert not any(code == 'automation.unmapped_param' for code, _, _ in issues)
    volume = root.find('.//Send/Volume')
    lane, = [p for p in root.iter('Points') if p.find('Target').get('parameter') == volume.get('id')]
    assert lane.get('unit') == volume.get('unit') == 'decibel'
    assert points(lane) == [(0, -12, 'linear'), (4, -3, 'hold')], points(lane)
    multiplier = 'automate lead.send.wet.gain_linear = curve([[1, 0%], [2, 50%]], "step")\n'
    issues, root, _ = approximate(phrase + routing + multiplier)
    volume = root.find('.//Send/Volume')
    lane, = [p for p in root.iter('Points') if p.find('Target').get('parameter') == volume.get('id')]
    assert lane.get('unit') == volume.get('unit') == 'linear'
    base = 10 ** (-9 / 20)
    for (t, value, mode), (time, gain) in zip(points(lane), [(0, base), (1, 0), (2, base / 2)], strict=True):
        assert t == time and isclose(value, gain, abs_tol=1e-6) and mode == 'hold'
    issues, root, _ = approximate(phrase + routing + multiplier + 'automate lead.send.wet.gain_db: -6dB -> -3dB\n')
    assert root.find('.//Send') is None
    assert {path for code, path, _ in issues if code == 'automation.unmapped_param'} == {
        'lead.send.wet.gain_linear', 'lead.send.wet.gain_db'}

    # A rejected tap must not turn a normal submix into an effect return.
    for graph, code in [(pre.replace('master, sends', 'master @ -3dB, sends'), 'edge.unmapped'),
                        (routing.replace('wet: -9dB', 'master: -9dB'), 'edge.send_to_master')]:
        cli.score(phrase + graph)
        before = dest.read_bytes()
        refusal = export(cli, dest, '--strict', refused=True)
        assert dest.read_bytes() == before and any(c == code for c, _, _ in refusal[0]), refusal
        assert export(cli, dest) == refusal
        with ZipFile(dest) as z:
            root = ET.fromstring(z.read('project.xml'))
        assert root.find(".//Track[@name='wet']/Channel").get('role') == 'submix'
        master = root.find(".//Track[@name='master']/Channel")
        assert master.get('role') == 'master' and 'destination' not in master.attrib
        if code == 'edge.unmapped':
            assert root.find('.//Send') is None
        else:
            assert root.find('.//Send').get('destination') == master.get('id')

    def wheel(instrument, down, up, clipped=False):
        cli.score(phrase + f'track lead = line -> {instrument} -> master\n')
        issues, _ = export(cli, dest)
        assert (('gesture.pitch_bend_out_of_range', 'line', 'Approximated') in issues) == clipped, issues
        if clipped:
            before = dest.read_bytes()
            assert export(cli, dest, '--strict', refused=True)[0] == issues and dest.read_bytes() == before
        with ZipFile(dest) as z:
            root = ET.fromstring(z.read('project.xml'))
        lane, = [p for p in root.iter('Points') if p.find('Target').get('expression') == 'pitchBend']
        assert lane.get('unit') == 'normalized'
        assert points(lane) == [(0, down, 'hold'), (.5, .5, 'hold'), (2, up, 'hold'), (2.5, .5, 'hold')], points(lane)

    wheel('synth.studio()', .25, .75)
    phrase = phrase.replace('-1st', '-3st').replace('(1st)', '(2st)')
    wheel('synth.studio()', 0, 1, clipped=True)
    (cli.root / 'plugins.json').write_text(json.dumps({
        'wheel': {'path': 'Missing.clap', 'class': 'org.example.wheel', 'bend_range': {'up': 8, 'down': 4}}}))
    wheel('clap("wheel")', .125, .625)
    wheel('clap("wheel", bend_range = 4st)', .125, .75)
    wheel('clap("wheel", bend_range = {up: 0st, down: 6st})', .25, .5, clipped=True)


def meters(cli):
    score = SPINE.replace('4/4', '4/4, a [bar 2]: 3/4').replace('a:1', 'a:2')
    score += ('part phrase = note(C4, 1beats, gate = 1.0).shift(4beats)\n'
              'track lead = phrase -> synth.studio() -> master\n')
    dest = cli.root / 'meter.mid'

    def signatures(events):
        return [(t / SMF, v[0], 1 << v[1]) for t, op, k, v in events if (op, k) == (255, 88)]

    cli.score(score)
    export(cli, dest, '--strict')
    expected = [(0, 4, 4), (4, 3, 4)]
    assert signatures(midi_tracks(dest)['target']) == expected
    project = dest.with_suffix('.dawproject')
    export(cli, project, '--strict')
    with ZipFile(project) as z:
        root = ET.fromstring(z.read('project.xml'))
        assert [(float(p.get('time')), int(p.get('numerator')), int(p.get('denominator')))
                for p in root.iter('TimeSignaturePoint')] == expected

    args = ('import', 'midi', dest, '--part', 'copy', '--piece', 'song.mz', '--json')
    imported = json.loads(run(cli, *args).stdout)
    assert not any('meter' in line for line in imported['diagnostics']), imported
    cli.score(score + imported['source'])
    note, = cli.run('eval')['performed']['copy']['tones']
    assert (note['pitch_midi'], note['onset_s'], note['release_s']) == (60, 2, 2.5), note
    cli.score(score.replace(', a [bar 2]: 3/4', ''))
    warnings = json.loads(run(cli, *args).stdout)['diagnostics']
    assert [line for line in warnings if 'meter' in line] == [
        "the file's meter at 4beats (3/4) differs from the piece's; the notes follow the piece's bars"], warnings

    # Signature changes between and on tempo steps must never move the
    # conductor backwards, lose a step, or perturb the next bar's position.
    cli.score(score.replace('4/4, a [bar 2]: 3/4', '7/8, a [bar 2]: 5/8, a [bar 3]: 2/4')
              .replace('a:2', 'a:3').replace('120bpm', 'ramp(120bpm -> 90bpm)'))
    issues, _ = export(cli, dest)
    assert ('transport.tempo_ramp', 'a#1', 'Approximated') in issues, issues
    events = midi_tracks(dest)['target']
    assert signatures(events) == [(0, 7, 8), (3.5, 5, 8), (6, 2, 4)], events
    assert [t for t, op, k, _ in events if (op, k) == (255, 81)] == [i * SMF for i in range(8)], events


def device_defaults(cli):
    dest = cli.root / 'devices.dawproject'
    cli.score(SPINE.replace('a:1', 'a:1 b:1') + '''part singer in a : Vocal(voice = "alto", mode = Melody) = note(C4)
part singer in b : Vocal(voice = "tenor", mode = Rap) = note(D4)
track vox = singer -> vocal.synth() -> master
''')
    export(cli, dest)
    with ZipFile(dest) as z:
        plugin = ET.fromstring(z.read('project.xml')).find(".//ClapPlugin[@name='vox.instrument']")
        kind, _, metadata = native_state(z, plugin)
        assert kind == 'vocal.synth' and metadata['voice_mode'] == {'Vocal': {'voice': 'tenor', 'mode': 'Rap'}}, metadata

    # The summing faders must target their own parameters, not the bus
    # output or the kit's individual pads.
    cli.score(SPINE + '''track beat = note(36) -> kit({kick: {source: synth.drums(), midi_note: 36}}) -> band
bus band = [fx.gain(-6dB)] -> master
automate beat.kit_sum.pan: -50% -> 50%
automate band.in.gain_db: 0dB -> -12dB
automate band.out.gain_db: -1dB -> -3dB
''')
    issues, _ = export(cli, dest)
    with ZipFile(dest) as z:
        root = ET.fromstring(z.read('project.xml'))
        strips = {t.get('name'): t.find('Channel') for t in root.findall('Structure/Track')}
        assert strips['beat.kick'].get('destination') == strips['beat'].get('id')
        assert strips['beat'].get('role') == 'submix' and strips['beat'].get('destination') == strips['band'].get('id')
        for device, param, start, stop in [('beat.kit_sum', 'pan', .25, .75),
                                           ('band.in', 'gain_db', 96 / 120, 84 / 120),
                                           ('band', 'gain_db', 95 / 120, 93 / 120)]:
            target = root.find(f".//ClapPlugin[@name='{device}']//RealParameter[@name='{param}']")
            lane, = [p for p in root.iter('Points') if p.find('Target').get('parameter') == target.get('id')]
            assert lane.get('unit') == target.get('unit') == 'normalized'
            assert isclose(float(target.get('value')), start, abs_tol=1e-7)
            plugin = root.find(f".//ClapPlugin[@name='{device}']")
            _, knobs, _ = native_state(z, plugin)
            expected = -0.5 if param == 'pan' else start * 120 - 96
            assert isclose(knobs[param], expected, abs_tol=1e-6)
            assert points(lane) == [(0, start, 'linear'), (4, stop, 'hold')], (device, points(lane))
    for path in ('beat.kit_sum.pan', 'band.in.gain_db', 'band.out.gain_db'):
        assert ('automation.host_smoothed', path, 'Approximated') in issues, issues
        assert ('automation.unmapped_param', path, 'Dropped') not in issues, issues

    # An automation lane can start well after the attack. Don't anticipate
    # that point or disturb an unrelated constructor setting.
    cli.score(SPINE + '''track lead = note(C4) -> synth.studio(cutoff = 1200Hz, waveform = "sine") -> master
automate lead.instrument.cutoff_hz = curve([[1beats, 1800Hz], [2beats, 400Hz]], "step")
''')
    export(cli, dest)
    with ZipFile(dest) as z:
        root = ET.fromstring(z.read('project.xml'))
        synth = root.find(".//ClapPlugin[@name='lead.instrument']")
        _, knobs, _ = native_state(z, synth)
        assert (knobs['cutoff_hz'], knobs['waveform']) == (1200, 2)
        target = synth.find(".//RealParameter[@name='cutoff_hz']")
        lane, = [p for p in root.iter('Points') if p.find('Target').get('parameter') == target.get('id')]
        assert isclose(float(target.get('value')), (1200 - 20) / 19980, abs_tol=1e-7)
        assert [(t, round(20 + 19980 * v)) for t, v, _ in points(lane)] == [(0, 1200), (1, 1800), (2, 400)]


def envelope(payload, **fields):
    return json.dumps({'format': 'mz-plugin-state', 'state_base64': b64encode(payload).decode(), **fields}).encode()


def external(cli):
    # A structural export may read a preset but must not need the plug-in installed.
    voice = 'org.example.voice'
    (cli.root / 'plugins.json').write_text(json.dumps({'guest': {'path': 'A&B.clap', 'class': voice, 'state': 'voice.raw'}}))
    dest, state = cli.root / 'guest.dawproject', cli.root / 'voice.raw'
    permissive = cli.root / 'lossy.dawproject'
    raw = b'\x01\x00opaque\xff'
    header = b'clap\x00\x00\x00\x11org.example.voice'
    preset = header + raw
    wrong = b'clap\0\0\0\x05other' + raw
    broken = b'clap\0\0\0\x05bad'
    control = b'\0ctrl\xee'
    framed = b'MZV3' + struct.pack('<I', len(raw)) + raw + control

    def score(args):
        cli.score(SPINE + f'track soloist = note(C4) -> clap({args}, p7 = 0.25) -> master\n')

    def accepted(data, expected=preset):
        state.write_bytes(data)
        export(cli, dest, '--strict')
        with ZipFile(dest) as z:
            root = ET.fromstring(z.read('project.xml'))
            plugin = root.find(".//ClapPlugin[@name='soloist.instrument']")
            assert plugin.get('deviceID') == 'org.example.voice'
            assert float(plugin.find(".//RealParameter[@parameterID='7']").get('value')) == .25
            path = plugin.find('State').get('path')
            assert path == f'plugins/{sha256(expected).hexdigest()}.clap-preset' and z.read(path) == expected

    def rejected(data, code):
        state.write_bytes(data)
        before = dest.read_bytes()
        report = export(cli, dest, '--strict', refused=True)
        assert ('device.external_state_' + code, 'soloist.instrument', 'Dropped') in report[0], report
        assert dest.read_bytes() == before
        assert export(cli, permissive) == report
        with ZipFile(permissive) as z:
            plugin = ET.fromstring(z.read('project.xml')).find(".//ClapPlugin[@name='soloist.instrument']")
            assert plugin.get('deviceID') == voice and plugin.find('State') is None
        assert state.read_bytes() == data

    for args in ('"guest"', '"org.example.voice", state = "voice.raw"'):
        score(args)
        for data in (raw, preset, envelope(raw), envelope(preset), envelope(preset, plugin_id=voice)):
            accepted(data)
        for data, code in [(wrong, 'id_mismatch'), (broken, 'malformed'),
                           (envelope(wrong), 'id_mismatch'), (envelope(broken), 'malformed'),
                           (envelope(preset, plugin_id='other'), 'id_mismatch'),
                           (framed, 'container'), (envelope(framed), 'container')]:
            rejected(data, code)

    missing = cli.root / 'never-written.dawproject'
    state.write_bytes(envelope(wrong))
    export(cli, missing, '--strict', '--stems', refused=True)
    assert not missing.exists()
    rejected(envelope(wrong, plugin_id=voice), 'id_mismatch')
    rejected(envelope(raw, **{'class': 'other'}), 'id_mismatch')
    rejected(envelope(raw, plugin_id=voice, **{'class': 'other'}), 'id_mismatch')
    rejected(b'{"state_base64":"***"}', 'malformed')
    rejected(envelope(raw, controller=b64encode(control).decode()), 'container')
    rejected(header + wrong, 'malformed')
    rejected(header + framed, 'container')
    rejected(envelope(envelope(wrong)), 'malformed')
    accepted(header + envelope(raw))
    accepted(envelope(raw, controller=''))
    for opaque in (b'{not json', b'{"state":"abc"}', b'{"state_base64":"YQ==","preset":"own"}'):
        accepted(opaque, header + opaque)

    # A written state takes precedence over the configured default. A path
    # with no known class can learn the ID from a validated inner preset.
    score('"guest", state = "override.raw"')
    (cli.root / 'override.raw').write_bytes(envelope(preset))
    accepted(wrong)
    score('"./uninstalled.clap", state = "voice.raw"')
    accepted(envelope(preset))
    score('"guest"')
    before = dest.read_bytes()
    state.write_bytes(raw)
    run(cli, 'dawproject', 'song.mz', '--stems', '-o', dest, status=None)
    assert dest.read_bytes() == before

    # The score uses a generic alias, not a file extension. Resolve the
    # actual class without a host and emit a standard VST3 chunk directory.
    uid = '112233445566778899AABBCCDDEEFF01'
    entry = {'path': 'Soft Keys.vst3', 'class_id': uid, 'state': 'voice.raw'}
    wrapped = json.dumps({'format': 'mz-plugin-state', 'class': uid, 'component': b64encode(raw).decode(),
                          'controller': b64encode(control).decode()}).encode()
    index = 48 + len(raw) + len(control)
    preset = (struct.pack('<4sI32sQ', b'VST3', 1, uid.encode(), index) + raw + control +
              struct.pack('<4sI4sQQ4sQQ', b'List', 2, b'Comp', 48, len(raw), b'Cont', 48 + len(raw), len(control)))
    rejected(preset, 'container')
    rejected(envelope(preset), 'container')
    (cli.root / 'plugins.json').write_text(json.dumps({'keys': entry}))
    cli.score(SPINE + 'track soloist = note(C4) -> plugin("keys") -> master\n')
    for data in (framed, wrapped, preset, envelope(preset)):
        state.write_bytes(data)
        export(cli, dest, '--strict')
        with ZipFile(dest) as z:
            plugin = ET.fromstring(z.read('project.xml')).find(".//Vst3Plugin[@name='soloist.instrument']")
            assert plugin.get('deviceID') == '11223344-5566-7788-99AA-BBCCDDEEFF01'
            assert plugin.get('deviceRole') == 'instrument'
            path = plugin.find('State').get('path')
            assert path == f'plugins/{sha256(preset).hexdigest()}.vstpreset' and z.read(path) == preset
    before = dest.read_bytes()
    for data, loss in [(preset.replace(uid.encode(), b'A' * 32), 'id_mismatch'),
                       (wrapped.replace(uid.encode(), b'A' * 32), 'id_mismatch'),
                       (envelope(preset.replace(uid.encode(), b'A' * 32), plugin_id=uid), 'id_mismatch'),
                       (envelope(header + raw), 'malformed'),
                       (framed[:8], 'malformed'), (preset[:-1], 'malformed')]:
        state.write_bytes(data)
        issues, _ = export(cli, dest, '--strict', '--stems', refused=True)
        assert ('device.external_state_' + loss, 'soloist.instrument', 'Dropped') in issues, issues
        assert dest.read_bytes() == before
    state.unlink()
    issues, _ = export(cli, dest)
    assert ('device.external_state_unreadable', 'soloist.instrument', 'Dropped') in issues
    with ZipFile(dest) as z:
        plugin = ET.fromstring(z.read('project.xml')).find(".//Vst3Plugin[@name='soloist.instrument']")
        assert plugin.find('State') is None

    # Not requesting a preset differs from requesting an unreadable one.
    # The track and class survive permissive export even if the receiver
    # cannot instantiate the device. Strict publication must stay atomic.
    for path, ident, tag in [('Guest.clap', voice, 'ClapPlugin'), ('Guest.vst3', uid, 'Vst3Plugin')]:
        (cli.root / 'plugins.json').write_text(json.dumps({'keys': {'path': path, 'class': ident}}))
        before = dest.read_bytes()
        report = export(cli, dest, '--strict', refused=True)
        assert dest.read_bytes() == before and export(cli, dest) == report
        assert ('device.external_state_absent', 'soloist.instrument', 'Approximated') in report[0], report
        with ZipFile(dest) as z:
            root = ET.fromstring(z.read('project.xml'))
            dev = root.find(f".//{tag}[@name='soloist.instrument']")
            assert dev.get('deviceID').replace('-', '') == ident and dev.find('State') is None
            assert [n.get('key') for n in root.iter('Note')] == ['60']


def track(*events):
    data, last = bytearray(), 0
    for tick, message in events:
        delta, last = tick - last, tick
        assert 0 <= delta < 1 << 28
        groups = [delta & 127]
        while delta >= 128:
            delta >>= 7
            groups.append(128 | (delta & 127))
        data.extend(reversed(groups))
        data.extend(bytes.fromhex(message))
    data.extend(b'\0\xff\x2f\0')
    return struct.pack('>4sI', b'MTrk', len(data)) + data


def smf(*chunks, ppq=SMF):
    return struct.pack('>4sIHHH', b'MThd', 6, int(len(chunks) > 1), len(chunks), ppq) + b''.join(chunks)


def imports(cli):
    piece = cli.root / 'target'
    piece.mkdir()
    (piece / 'spine.mz').write_text(SPINE + 'part taken = note(C3)\n')
    source = cli.root / 'take.mid'
    output = cli.root / 'take.mz'

    def take(*args, status=0, name='copy'):
        return run(cli, 'import', 'midi', source, '--part', name, '--piece', piece, *args, status=status)

    def play(text):
        cli.score(SPINE + text)
        tones = cli.run('eval')['performed']['copy']['tones']
        return sorted((t['pitch_midi'], round(t['onset_s'] * 2 * PPQ), round(t['release_s'] * 2 * PPQ),
                       round(t['velocity'] * 100)) for t in tones)

    other = track((0, '90 30 7f'), (SMF, '80 30 00'))
    for bad in (b'not MIDI', smf(other)[:-6], smf(other, ppq=0), smf(other, ppq=0xe728)):
        source.write_bytes(bad)
        take('-o', output, status=None)
        assert not output.exists()
    # A complete file can still have ambiguous edges. Close repeated keys FIFO,
    # end the last held note at EOT, and never guess in readable mode.
    source.write_bytes(smf(track((0, '80 31 00'), (0, '90 3c 7f'), (7, '3c 7f'), (14, '3c 00'),
                                 (15, 'b0 01 40'), (21, '90 3e 7f'), (28, '3e 00')), ppq=7))
    damaged = take()
    assert '49' in damaged.stderr and damaged.stderr.count('60') >= 2, damaged.stderr
    assert 'rounded' in damaged.stderr.lower() and 'note-off' in damaged.stderr.lower(), damaged.stderr
    assert play(damaged.stdout) == [(60, 0, 2 * PPQ, 100), (60, PPQ, 4 * PPQ, 100), (62, 3 * PPQ, 4 * PPQ, 100)]
    take('--readable', '960000', status=None)

    def selection(on=1, early=2):
        # Track 2, channel 3: a chord and a single attack. Running status,
        # velocity-zero releases and CC88 are intentional. One file tick = 32 score ticks.
        conductor = track((0, 'ff 51 03 09 27 c0'), (0, 'ff 58 04 03 02 18 08'))
        notes = track((0, '90 31 7f'), (0, 'b2 01 7f'), (0, 'e2 00 50'), (0, '92 3c 7f'), (0, '40 7f'),
                      (27600, '3c 00'), (27600, '40 00'), (SMF, '80 31 00'), (SMF + on, 'b2 58 7f'),
                      (SMF + on, '92 43 5f'), (57600 - early, '43 00'))
        source.write_bytes(smf(conductor, other, notes))

    selection()
    assert '--track' in take(status=None).stderr
    assert '--channel' in take('--track', '2', status=None).stderr
    for options in [('--track', '0'), ('--track', '3'), ('--track', '2', '--channel', '2'),
                    ('--track', '1', '--channel', '0'), ('--track', '1', '--channel', '17')]:
        take(*options, status=None)
    take('--track', '1', status=None, name='taken')
    chosen = ('--track', '2', '--channel', '3')
    take(*chosen, '--readable', '63', '-o', output, status=None)  # only the release exceeds the budget
    selection(on=3)
    take(*chosen, '--readable', '64', '-o', output, status=None)  # only the attack exceeds the budget
    assert not output.exists()
    selection()
    result = take(*chosen, '--readable', '64', '-o', output)
    assert all(word in result.stderr.lower() for word in ('controller', 'pitch-bend', 'tempo', 'meter')), result.stderr
    timing = re.findall(r'MIDI (\d+) at tick (\d+)\s+gate (\d+)%\s+onset ([+-]\d+) ticks\s+release ([+-]\d+) ticks', result.stderr)
    assert [tuple(map(int, row)) for row in timing] == [(60, 0, 92, 0, 0), (64, 0, 92, 0, 0), (67, PPQ + 32, 92, -32, 64)], result.stderr
    written = output.read_text()
    assert play(written) == [(60, 0, 883200, 100), (64, 0, 883200, 100), (67, PPQ, PPQ + 883200, 75)]
    take('--track', '1', '-o', output, status=None)
    assert output.read_text() == written
    # Exact mode keeps performed lengths, including a note clipped at the form end.
    source.write_bytes(smf(track((0, '90 3c 7f'), (SMF // 2, '3c 00'), (3 * SMF, '40 7f'), (5 * SMF, '40 00'))))
    exact = take()
    assert 'end' in exact.stderr and play(exact.stdout) == [(60, 0, PPQ // 2, 100), (64, 3 * PPQ, 4 * PPQ, 100)]
    take('--readable', '960000', status=None)

    # Same-key unisons with unequal releases normally collapse. Both F#2
    # attacks also cross a barline, where two plain ties can't identify
    # which release belongs to which attack.
    spine = SPINE.replace('form a:1', 'form a:2')
    (piece / 'spine.mz').write_text(spine)
    source.write_bytes(smf(track((0, '90 3c 7f'), (0, '3c 40'), (SMF, '3c 00'), (2 * SMF, '3c 00'),
                                 (3 * SMF, '2a 7f'), (4 * SMF - 35, '2a 40'), (4 * SMF + 53, '2a 00'),
                                 (5 * SMF, '2a 00'), (6 * SMF, '40 7f'), (7 * SMF, '40 00'))))
    result = take()
    assert result.stderr.count('pairing releases in attack order') == 2, result.stderr
    cli.score(spine + result.stdout)
    tones = cli.run('eval')['performed']['copy']['tones']
    actual = sorted((t['pitch_midi'], round(t['onset_s'] * 2 * SMF), round(t['release_s'] * 2 * SMF),
                     round(t['velocity'] * 100)) for t in tones)
    assert actual == [(42, 90000, 120053, 100), (42, 119965, 150000, 50),
                      (60, 0, 30000, 100), (60, 0, 60000, 50), (64, 180000, 210000, 100)], actual
    take('--readable', str(PPQ), status=None)


def publication(cli):
    piece = cli.root / 'publish'
    piece.mkdir()
    spine = piece / 'spine.mz'
    spine.write_text(SPINE)
    source = cli.root / 'one.mid'
    source.write_bytes(smf(track((0, '90 3c 7f'), (SMF, '80 3c 00'))))
    args = ('import', 'midi', source, '--part', 'copy', '--piece', piece)
    dest = piece / 'copy.mz'
    preview = run(cli, *args).stdout
    assert 'part copy' in preview and list(piece.iterdir()) == [spine]
    assert 'daemon.absent' in run(cli, *args, '--daemon', '-o', dest, status=4).stderr
    run(cli, *args, '--daemon', '--no-daemon', '-o', dest, status=2)
    alias = cli.root / 'redirect'
    alias.symlink_to(piece, target_is_directory=True)
    run(cli, *args, '-o', alias / dest.name, status=4)
    assert not dest.exists()
    server = json.loads(run(cli, 'daemon', 'restart', piece, '--json').stdout)
    try:
        with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as actor:
            actor.settimeout(2)
            actor.connect('\0' + server['socket'][1:])

            def send(kind, label, client=0, epoch=0):
                message = dict(kind=kind, protocol=server['protocol'], build=server['build'], client=client,
                               epoch=epoch, label=label, worker=0, force=False, error='', status=None)
                actor.sendall(json.dumps(message).encode())
                response = json.loads(actor.recv(65536))
                assert response['kind'] == kind, response
                return response

            owner = send('hello', 'editor')['client']
            epoch = send('acquire', 'edit', owner)['epoch']
            assert run(cli, *args, '--daemon').stdout == preview
            for flags in ((), ('--daemon',)):
                assert 'active_lease' in run(cli, *args, *flags, '-o', dest, status=4).stderr
            assert 'daemon.active' in run(cli, *args, '--no-daemon', '-o', dest, status=4).stderr
            # A different --piece cannot be used to write behind this editor's back.
            cli.score(SPINE)
            assert 'active_lease' in run(cli, *args[:-1], 'song.mz', '-o', dest, status=4).stderr
            assert list(piece.iterdir()) == [spine] and spine.read_text() == SPINE
            send('release', 'edit', owner, epoch)
            send('acquire', 'transport', owner)
            run(cli, *args, '--daemon', '-o', dest)
        assert dest.read_text().rstrip() == preview.rstrip() and spine.read_text() == SPINE
        assert (piece / '.bmz/journal/revision').read_text() == '1'
        assert json.loads(run(cli, 'eval', piece, '--json').stdout)['performed']['copy']['tones'][0]['pitch_midi'] == 60
        run(cli, *args[:4], 'different', '--piece', piece, '-o', dest, status=4)
        assert dest.read_text().rstrip() == preview.rstrip()
    finally:
        run(cli, 'daemon', 'stop', piece, '--force')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='bmz-interchange-') as directory:
        cli = record['Cli'](Path(directory), Path(sys.argv[1]).resolve(strict=True))
        exports(cli)
        controller_range(cli)
        switches(cli)
        returns_and_wheel(cli)
        conductor_title(cli)
        meters(cli)
        device_defaults(cli)
        external(cli)
        imports(cli)
        publication(cli)
    print('interchange: DAWProject, SMF, fidelity, safe publication and MIDI import passed')
