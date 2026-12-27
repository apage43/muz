#!/usr/bin/env python3
"""Compare the events applied by the in-tree probes: check-midi-events.py build/bmz [--reference /path/to/mz]."""
import argparse
from itertools import zip_longest
import json
import math
from pathlib import Path
import runpy
import shutil
import subprocess
import tempfile
from typing import NamedTuple


Cli = runpy.run_path(str(Path(__file__).with_name('check-record.py')))['Cli']
RATE = 8000
# One second before section b, floored to the reference render grid.
ORIGIN = (16000 - RATE) // 256 * 256
FLAGS = ('--no-daemon', '--fresh', f'--sample-rate={RATE}')


class Event(NamedTuple):
    frame: int
    kind: str
    channel: int
    key: int
    note: int
    value: float
    detail: float


def read_events(path, block):
    # Do not sort or reconstruct note IDs. Only turn the host's block-relative
    # sample offsets into positions on the plugin's own transport timeline.
    events = []
    for line in path.read_text().splitlines():
        start, size, offset, kind, channel, key, note, value, detail = line.split()
        start, size, offset = int(start), int(size), int(offset)
        assert 0 <= offset < size and (not block or size <= min(block, 4096)), line
        event = Event(start + offset, kind, int(channel), int(key), int(note), float(value), float(detail))
        assert not events or events[-1].frame <= event.frame, (events[-1:], event)
        events.append(event)
    assert events, 'probe received no events'
    return events


def compare(label, expected, actual):
    for i, (a, b) in enumerate(zip_longest(expected, actual)):
        if a != b:
            raise AssertionError((label, 'event', i, 'expected', a, 'received', b, 'previous', actual[max(0, i-2):i]))


def cases(fmt):
    edge = '''part line in a : Poly {
  score { | c4:q@vel(50%)@ks(24)@cc(1,50%)@bend(-2st) c4:q@vel(75%)@bend(1st) [e4 g4]:q@vel(25%) r:q | }
  with gate(100%)
}'''
    yield 'boundary', edge, '', ''
    yield 'latched', '''part line in a : Poly {
  score { | c4:q@ks(24) d4:q@ks(24) e4:q@ks(25) r:q | }
}''', ', keyswitch_mode = "latched"', ''
    link = '''part line in a : MonoLegato {
  score { | c4~>d4:h@glide(40ms) r:h | }
}'''
    yield 'legato', link, ', legato_notes = true', ''
    yield 'glide', link, '', ''
    note = 'part line : Poly = note(C4, 1beats, velocity = 0.5, gate = 1.0)'
    yield 'pressure', note + '.express({ pressure: 0.25 })', '', ''
    # The VST3 probe lists only volume and tuning. The optional enumeration
    # must not suppress standard pan and brightness messages. Gain is a knob,
    # not an expression lane, and must never show up as a parameter change.
    yield 'colour', note + '.express({ pan: 0.1, timbre: 0.75, Gain: 0.25 })', '', ''
    yield 'unmapped-cc', '''part line in a : Poly {
  score { | c4:q@cc(2,50%) r:q r:h | }
  with gate(100%)
}''', '', 'clap-only' if fmt == 'clap' else ''
    # Unassigned note metadata must not become a same-named plugin knob.
    yield 'ramp', note + '.express({ volume: [[0, 0.25], [1, 0.75]], unassigned: 0.4 })', '', ''
    yield 'chase-glide', '''part line in a : MonoLegato {
  score { | c4~>g4:h.@glide(500ms) r:q | }
}
part line in b : MonoLegato { score { | a4:q r:q r:h | } }''', '', ''
    yield 'chase-ramp', '''part line in a : Poly = note(C4, 4beats, gate = 0.75).express({ volume: [[0, 0.25], [1, 1.0]] })
part line in b : Poly { score { | a4:q r:q r:h | } }''', '', ''
    yield 'chase', '''part line in a : Poly {
  score { | c4:w@ks(24)@cc(1,50%)@bend(-2st) | }
}
part line in b : Poly { score { | d4:q r:q r:h | } }''', '', ''
    # A mapper can accept CC1 without a wheel; CLAP may have no MIDI port
    # at all. In either case the channel bend has to enter note tuning.
    raw = edge.replace('@cc(1,50%)', '@cc(1,64)')
    yield 'no-wheel', raw, '', 'clap-only' if fmt == 'clap' else 'cc-only'
    if fmt == 'clap':
        yield 'midi', edge.replace('@vel(50%)', '@vel(0.1%)'), '', 'midi-only'
        yield 'midi-lanes', note + '.express({ pressure: 0.25, tuning: 0.5, volume: 0.75 })', '', 'midi-only'


def check(label, name, fmt, events):
    # These are independent musical invariants, not a recorded renderer dump.
    # Parameter changes are a separate VST3 bus: our probe applies its queues
    # before the note list at the same sample, in queue encounter order.
    vst = fmt == 'vst3'
    notes = [e for e in events if e.kind in ('on', 'off')]
    held = {}
    for e in notes:
        assert e.channel == 0 and 0 <= e.key <= 127, (label, e)
        if e.kind == 'on':
            assert e.note >= 0 and e.note not in held and 0 < e.value <= 1, (label, e)
            held[e.note] = e.key
        else:
            assert e.value == 0 and held.pop(e.note, None) == e.key, (label, e)
    assert list(held.values()) == ([25] if name == 'latched' else []), (label, held)
    if name == 'midi':
        assert all(e.kind == 'midi' and e.channel == 0 and e.note == -1 for e in events), events
        assert [(e.frame, e.detail, e.key, e.value) for e in events] == [
            (0, 144, 24, 100), (0, 176, 1, 64), (0, 224, 0, 32), (0, 144, 60, 1),
            (64, 128, 24, 0), (4000, 224, 0, 64), (4000, 224, 0, 96),
            (4000, 128, 60, 0), (4000, 144, 60, 95), (8000, 224, 0, 64),
            (8000, 128, 60, 0), (8000, 144, 64, 32), (8000, 144, 67, 32),
            (12000, 128, 64, 0), (12000, 128, 67, 0)], events
    elif name == 'midi-lanes':
        assert events == [Event(0, 'midi', 0, 60, -1, 64, 144),
                          Event(4000, 'midi', 0, 60, -1, 0, 128)], (label, events)
    elif name == 'unmapped-cc':
        assert [(e.frame, e.kind, e.key) for e in events] == [(0, 'on', 60), (4000, 'off', 60)], (label, events)
    elif name == 'colour':
        assert [e.kind for e in events] == ['on', 'expression', 'expression', 'off'], (label, events)
        channel, key = (-1, -1) if vst else (0, 60)
        # The source 0.1 rounds once to f32; both ABIs carry f64 pan.
        pan = (1 + 0.10000000149011612) / 2
        assert events[1:3] == [Event(0, 'expression', channel, key, notes[0].note, pan, 1),
                               Event(0, 'expression', channel, key, notes[0].note, .75, 5)], (label, events)
    elif name in ('boundary', 'no-wheel'):
        assert [(e.frame, e.kind, e.key) for e in notes] == [
            (0, 'on', 24), (0, 'on', 60), (64, 'off', 24), (4000, 'off', 60),
            (4000, 'on', 60), (8000, 'off', 60), (8000, 'on', 64), (8000, 'on', 67),
            (12000, 'off', 64), (12000, 'off', 67)], (label, notes)
        assert math.isclose(notes[0].value, 100 / 127, abs_tol=1e-7)
        assert [notes[i].value for i in (1, 4, 6, 7)] == [.5, .75, .25, .25]
        if name == 'boundary':
            if vst:
                assert [(e.frame, e.detail, e.value) for e in events if e.kind == 'param'] == [
                    (0, 9, 64/127), (0, 10, 4096/16383), (4000, 10, 12288/16383), (8000, 10, 8192/16383)], events
            else:
                assert [e.kind for e in events if e.frame == 0] == ['on', 'midi', 'midi', 'on'], events
                assert [(e.frame, e.channel, e.detail, e.key, e.value) for e in events if e.kind == 'midi'] == [
                    (0, 0, 176, 1, 64), (0, 0, 224, 0, 32), (4000, 0, 224, 0, 64),
                    (4000, 0, 224, 0, 96), (8000, 0, 224, 0, 64)], events
        elif vst:
            assert notes[1].detail == -200 and notes[4].detail == 100, (label, notes)
            assert [(e.detail, e.value) for e in events if e.kind == 'param'] == [(9, 64/127)]
            assert any(e.kind == 'expression' and e.note == notes[1].note and e.frame == 4000 and
                       math.isclose(e.value, .5 + 2/240) for e in events), events
        else:
            assert not any(e.kind == 'midi' for e in events)
            assert any(e.kind == 'expression' and (e.channel, e.key, e.note) == (-1, -1, -1) and
                       e.value == 64/127 for e in events), events
            assert any(e.kind == 'expression' and e.note == notes[1].note and e.value == -2 for e in events)
    elif name == 'latched':
        assert [(e.frame, e.kind, e.key) for e in notes if e.key < 30] == [
            (0, 'on', 24), (8000, 'off', 24), (8000, 'on', 25)], (label, notes)
    elif name == 'legato':
        assert [(e.frame, e.kind, e.key) for e in notes if e.frame == 4000] == [
            (4000, 'on', 62), (4000, 'off', 60)], (label, notes)
    elif name == 'glide':
        assert [(e.kind, e.key) for e in notes] == [('on', 60), ('off', 60)], (label, notes)
        points = [e for e in events if e.kind == 'expression']
        assert [e.frame for e in points] == list(range(4064, 4321, 64)), (label, points)
        for i, e in enumerate(points, 1):
            assert e.note == notes[0].note and e.detail == 2
            assert math.isclose(e.value, .5 + i*.4/240 if vst else i*.4, abs_tol=1e-7), (label, e)
    elif name == 'pressure':
        if vst:
            assert [e.kind for e in events] == ['on', 'off'], (label, events)
        else:
            assert [e.kind for e in events] == ['on', 'expression', 'off'], (label, events)
            assert events[1] == Event(0, 'expression', 0, 60, notes[0].note, .25, 6), events
    elif name == 'ramp':
        points = [e for e in events if e.kind == 'expression']
        assert [e.frame for e in points] == [*range(0, 4000, 64), 4000], (label, points)
        assert events[-1].kind == 'off' and events[-1].frame == 4000
        for e in points:
            assert e.note == notes[0].note and e.detail == 0
            assert math.isclose(e.value, (.25 + .5 * e.frame/4000) / (4 if vst else 1), abs_tol=1e-7), (label, e)
    elif name == 'chase-glide':
        # The seek intercepts a 60→67 slide. VST3 carries the initial
        # detune in cents and subsequent changes relative to the attack.
        attack = 60 + 7 * (ORIGIN - 6000) / 4000
        key = round(attack)
        assert (notes[0].frame, notes[0].key) == (ORIGIN, key), notes
        assert math.isclose(notes[0].detail, 100 * (attack - key) if vst else 0, abs_tol=5e-6), notes
        points = [e for e in events if e.kind == 'expression']
        start = ORIGIN + 64 if vst else ORIGIN
        assert [e.frame for e in points] == [*range(start, 10000, 64), 10000], (label, points)
        for e in points:
            pitch = 60 + 7 * (e.frame - 6000) / 4000
            assert math.isclose(e.value, .5 + (pitch - attack)/240 if vst else pitch - key, abs_tol=2e-7), (label, e)
    elif name == 'chase-ramp':
        points = [e for e in events if e.kind == 'expression']
        assert [e.frame for e in points] == [*range(ORIGIN, 12000, 64), 12000], (label, points)
        for e in points:
            value = .25 + .75*e.frame/12000
            assert math.isclose(e.value, value / (4 if vst else 1), abs_tol=1e-7), (label, e)
    elif name == 'chase':
        assert [(e.frame, e.kind, e.key) for e in notes[:3]] == [
            (ORIGIN, 'on', 24), (ORIGIN, 'on', 60), (ORIGIN + 64, 'off', 24)], (label, notes)
        assert len([e for e in events if e.frame == ORIGIN and e.kind in ('param', 'midi')]) == 2
        assert any(e.frame == 16000 and e.kind == 'on' and e.key == 62 for e in notes)


def render_reference(cli, reference, name, path, section=()):
    cmd = [reference, 'render', 'song.mz', *FLAGS, *section, '-o', cli.root / f'{name}-reference.wav']
    result = subprocess.run(cmd, cwd=cli.root, env=cli.env | {'BMZ_PROBE_EVENTS': str(path)},
                            stdin=subprocess.DEVNULL, capture_output=True, timeout=20)
    assert result.returncode == 0 and path.exists(), (name, result.returncode, result.stdout[-1500:], result.stderr[-1500:])


def route_streams(label, directory, block, mode):
    # Identify receivers by their distinct opening pitches, never by PID or
    # launch order. Keep each complete ABI stream in its original order.
    # First key: second key, transition, release, CC1, initial wheel MSB.
    lines = {48: (55, 4000, 8000, 32, 32),
             64: (62, 4000, 12000, 64, 96),
             83: (77, 8000, 12000, 96, 32)}
    streams = {}
    for path in directory.iterdir():
        if not path.is_file():
            continue
        events = read_events(path, block)
        if mode == 'midi-only':
            assert all(e.kind == 'midi' for e in events), (label, events)
            notes = [(e.frame, 'on' if e.detail == 144 else 'off', e.key)
                     for e in events if e.detail in (144, 128)]
        else:
            notes = [(e.frame, e.kind, e.key) for e in events if e.kind in ('on', 'off')]
        assert notes, (label, events)
        first = notes[0][2]
        assert first in lines and first not in streams, (label, first, streams.keys())
        second, change, end, cc, wheel = lines[first]
        assert notes == [(0, 'on', first), (change, 'off', first),
                         (change, 'on', second), (end, 'off', second)], (label, notes)
        if mode == 'vst3':
            assert [(e.detail, e.value) for e in events if e.frame == 0 and e.kind == 'param'] == [
                (9, cc/127), (10, wheel*128/16383)], (label, events)
        else:
            assert [(e.detail, e.key, e.value) for e in events
                    if e.frame == 0 and e.kind == 'midi' and e.detail in (176, 224)] == [
                (176, 1, cc), (224, 0, wheel)], (label, events)
        streams[first] = events
    assert streams.keys() == lines.keys(), (label, 'receiving pitches', streams.keys())
    return streams


def parallel_routes(cli, reference, fmt, fault):
    mode = fault or fmt
    name = f'parallel-{mode}'
    cli.score('''piece receivers
meter 4/4
tempo 120bpm
form a:1
tail 0s
part lowline in a : Poly {
  score { | c3:q@cc(1,32)@bend(-2st) g3:q@bend(1st) r:h | }
  with gate(100%)
}
part midline in a : Poly {
  score { | e4:q@cc(1,64)@bend(1st) d4:h@bend(-2st) r:q | }
  with gate(100%)
}
part highline in a : Poly {
  score { | b5:h@cc(1,96)@bend(-2st) f5:q@bend(1st) r:q | }
  with gate(100%)
}
track lower = lowline -> {fmt}("probe") -> master @ 0dB
track middle = midline -> {fmt}("probe") -> master @ 0dB
track upper = highline -> {fmt}("probe") -> master @ 0dB
'''.replace('{fmt}', fmt))
    cli.env['BMZ_PROBE_FAULT'] = fault
    baseline = None
    if reference:
        directory = cli.root / f'{name}-reference.events'
        directory.mkdir()
        render_reference(cli, reference, name, directory)
        baseline = route_streams((name, 'reference'), directory, 0, mode)
    for threads in (1, 3):
        for block in (127, 4000, 5003):
            label = f'{name}-{threads}t-{block}'
            directory = cli.root / f'{label}.events'
            directory.mkdir()
            cli.env.update(BLOOD_THREADS=str(threads), BMZ_PROBE_EVENTS=str(directory))
            report, _ = cli.export(label, *FLAGS, '--profile', f'--block-size={block}')
            assert report['lost'] == 0 and all(p['lost'] == 0 for p in report['profiles']), (label, report['profiles'])
            streams = route_streams(label, directory, block, mode)
            if baseline is None:
                baseline = streams
            else:
                for key, expected in baseline.items():
                    compare((label, key), expected, streams[key])


def qualify(binary, reference, fmt, root):
    cli = Cli(root, binary)
    shutil.copy2(binary.with_name('bmz-host'), root / 'bmz-host')
    probe = (binary.parent / 'host' / 'fixtures' / f'Probe.{fmt}').resolve(strict=True)
    config = root / 'plugins.json'
    config.write_text(json.dumps({'probe': {'path': str(probe), 'bend_range': {'up': 2, 'down': 4}}}))
    cli.env.update(BMZ_PLUGIN_CONFIG=str(config), MZ_PLUGIN_CONFIG=str(config))
    for name, part, settings, mode in cases(fmt):
        label = f'{fmt}/{name}'
        section = ('--section=b', '--preview') if name.startswith('chase') else ()
        form = 'a:1 b:1' if section else 'a:1'
        cli.score(f'''piece witness
meter 4/4
tempo 120bpm
form {form}
tail 0s
{part}
track lead = line -> {fmt}("probe"{settings}) -> master @ 0dB
''')
        cli.env['BMZ_PROBE_FAULT'] = mode
        baseline = None
        if reference:
            path = root / f'{name}-reference.events'
            render_reference(cli, reference, name, path, section)
            baseline = read_events(path, 0)
        for block in ((64, 127, 4000) if name == 'boundary' else (127, 5003)):
            path = root / f'{name}-{block}.events'
            cli.env['BMZ_PROBE_EVENTS'] = str(path)
            report, _ = cli.export(f'{name}-{block}', *FLAGS, *section, '--profile', f'--block-size={block}')
            assert report['lost'] == 0 and path.exists(), (label, block, report['profiles'])
            if section:
                assert report['pre_roll_origin'] == ORIGIN, (label, block, report['pre_roll_origin'])
            events = read_events(path, block)
            check(label, name, fmt, events)
            if baseline is None:
                baseline = events
            else:
                compare((label, block), baseline, events)
    parallel_routes(cli, reference, fmt, '')
    if fmt == 'clap':
        parallel_routes(cli, reference, fmt, 'midi-only')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('bmz', type=Path)
    parser.add_argument('--reference', type=Path, help='run the Rust mz CLI against the same local probes')
    args = parser.parse_args()
    binary = args.bmz.resolve(strict=True)
    reference = args.reference.resolve(strict=True) if args.reference else None
    for fmt in ('clap', 'vst3'):
        with tempfile.TemporaryDirectory(prefix='bmz-events-') as directory:
            qualify(binary, reference, fmt, Path(directory))
    print('Hosted events: CLAP, MIDI-only and VST3 parallel routes, order, timing, switches, bend, pressure, legato and chase passed' +
          (' against mz' if reference else ' across block sizes'))


if __name__ == '__main__':
    main()
