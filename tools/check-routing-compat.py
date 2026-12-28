"""Compare resolved routing and rendered taps with the score's analytical signal paths."""

from math import floor, isclose
from ctypes import c_float
import json
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile


Cli = runpy.run_path(str(Path(__file__).with_name('check-record.py')))['Cli']
PPQ = 960000
RATE = 8000
CLOCK = '''meter 1/4, gap: 3/8
tempo 120bpm, gap: 60bpm
form turn:1 gap:1 turn:1
tail 0s
'''
SHORT = '''meter 1/4
tempo 120bpm
form a:1
tail 0s
'''
LOW = ('--sample-rate=8000', '--block-size=127')


def frame(seconds):
    return floor(seconds * RATE + 0.5)


def graph(cli):
    cli.score('piece routing\n' + CLOCK + '''
part phrase in turn = note(C4, 0.5beats)
part hits = stack([note(36, 1beats), note(38, 0.25beats).shift(0.25beats), note(36, 0.25beats).shift(2.5beats)])
track lead = phrase -> synth.studio() -> [fx.pitch_shift().id("bend"), fx.comp(sidechain = beat.kick @ -9dB).id("duck")] -> band @ -3dB, pan = -25%, sends = {trail: -12dB, air: {gain: -6dB, pre: true}}
track beat = hits -> kit({
    snare: {source: synth.drums(), midi_note: 38, choke_group: 2},
    kick: {source: synth.drums(), midi_note: 36, choke_group: 2, fx: [fx.gain().id("trim")], sends: {air: {gain: -14dB, pre: true}}}
}) -> bare @ -2dB
bus band = [fx.delay(time = 0.25beats)] -> master, sends = [{bus: "trail", gain: -11dB, pre: true}, {bus: "air", gain: -5dB}]
bus bare = -> master @ -4dB, sends = {air: {gain: -6dB, pre: true}}
bus trail = [fx.comp(sidechain = band @ -3dB)] -> master
bus air = -> master
automate lead.gain_db in turn: -9dB -> -3dB linear
automate lead.bend.cents in turn#2 [bars 1..2]: -0.25st -> 50c smooth
automate lead.duck.attack in gap: 5ms -> 0.025s
automate band.delay.time in gap: 0.25beats -> 0.5beats
automate beat.kick.send.air = curve([[0, -14dB], [1, -6dB], [2.5, -3dB]], "step")
automate lead.send.trail.gain_linear in turn#2 = curve([[-0.5beats, 0%], [0beats, 50%], [1.25beats, 100%]], "smooth_step")
automate lead.pan in gap [bars 1..2]: 25% -> -25%
mute [lead, beat.kick] during window(0.25beats, 0.5beats, ramp = 0.01beats, floor = -18dB)
mute lead during window(0.5beats, 0.75beats, ramp = 0beats, silent = true)
''')
    report = cli.run('eval')
    top, time = report['topology'], report['timeline']
    assert time['ppq'] == PPQ
    assert [(s['id'], frame(s['start_s']), frame(s['end_s'])) for s in time['sections']] == [
        ('turn#1', 0, 4000), ('gap#1', 4000, 16000), ('turn#2', 16000, 20000)]
    nodes = {n['node_id']: n for n in top['devices']}
    assert len(nodes) == len(top['devices'])
    tracks = {t['track_id']: t for t in top['tracks']}
    buses = {b['bus_id']: b for b in top['buses']}
    assert (tracks['lead']['part_id'], tracks['lead']['send_gain_db'], tracks['lead']['pan']) == ('phrase', -3, -0.25)
    assert nodes[tracks['lead']['instrument_node']]['spec']['type_id'] == 'synth.studio'
    assert [(p['id'], p['midi_note'], p['choke_group']) for p in tracks['beat']['pads']] == [
        ('beat.kick', 36, 2), ('beat.snare', 38, 2)]
    assert [s['bus'] for s in tracks['lead']['extra_sends']] == ['air', 'trail']  # record
    assert [s['bus'] for s in buses['band']['extra_sends']] == ['trail', 'air']  # list
    chains = {k: [(nodes[i]['path'], nodes[i]['spec']['type_id']) for i in r['insert_nodes']]
              for k, r in (tracks | buses).items() if r['insert_nodes']}
    assert chains == {'lead': [('lead.bend', 'fx.pitch_shift'), ('lead.duck', 'fx.comp')],
                      'band': [('band.delay', 'fx.delay')], 'trail': [('trail.comp', 'fx.comp')]}, chains
    assert [n['path'] for n in nodes.values() if n['spec']['synced']] == ['band.delay']
    # Collapse the reference graph's per-strip stereo nodes to named taps:
    # after inserts on a track/pad; unity input on processed buses; the single
    # summing fader on a bare bus. Detector edges always use the final output.
    expected = [
        ('lead', 'band', 'output', '', 'output', 0, False),
        ('beat', 'bare', 'output', '', 'output', 0, False),
        ('beat.kick', 'beat', 'pad', '', 'output', 0, False),
        ('beat.snare', 'beat', 'pad', '', 'output', 0, False),
        ('beat.kick', 'lead', 'sidechain', 'lead.duck', 'output', -9, False),
        ('band', 'trail', 'sidechain', 'trail.comp', 'output', -3, False),
        ('lead', 'air', 'send', 'lead.send.air', 'insert', -6, True),
        ('lead', 'trail', 'send', 'lead.send.trail', 'output', -12, False),
        ('beat.kick', 'air', 'send', 'beat.kick.send.air', 'insert', -14, True),
        ('band', 'trail', 'send', 'band.send.trail', 'input', -11, True),
        ('band', 'air', 'send', 'band.send.air', 'output', -5, False),
        ('bare', 'air', 'send', 'bare.send.air', 'output', -6, True),
        *((bus, 'master', 'output', '', 'output', 0, False) for bus in ('band', 'bare', 'air', 'trail')),
    ]
    actual = [tuple(e[k] for k in ('from', 'to', 'kind', 'stage', 'tap', 'db', 'pre')) for e in top['edges']]
    assert sorted(actual) == sorted(expected), actual
    order = {name: i for i, name in enumerate(top['order'])}
    assert len(order) == len(top['order']) and order.keys() == {n for e in expected for n in e[:2]}
    for src, dst, *_ in expected:
        assert order[src] < order[dst], (src, dst, order)
    cuts = [(m['target'], m['start'], m['end'], m['ramp'], m['floor_db'], m['silent']) for m in top['mutes']]
    assert cuts == [('beat.kick', 240000, 480000, 9600, -18, False), ('lead', 240000, 720000, 0, -76, True)], cuts

    # Match the resolved parameter owner/slot, not the spelling used in the
    # score. Verify both the graph's beat positions and timed export projection.
    lanes = []
    for a, timed in zip(top['automations'], time['automations'], strict=True):
        name = nodes[a['target_node']]['address'] + '.' + a['parameter']
        if name == 'lead.gain_db':
            assert nodes[a['target_node']]['path'] == 'lead.out'
        assert name == a['node_path'] == timed['node_path']
        pts = []
        for (tick, value, ramp), point in zip(a['waypoints'], timed['waypoints'], strict=True):
            assert (tick, value) == (point['tick'], point['value'])
            assert ramp == point['smooth']
            if a['shape'] == 'window':
                assert ramp == (name == 'beat.kick.mute.gain_db' and tick in (PPQ // 4, PPQ * 49 // 100))
            else:
                assert ramp == (a['shape'] in ('linear', 'smooth'))
            pts.append((tick / PPQ, frame(point['time_s']), value))
        lanes.append((name, a['param'], a['unit'], a['shape'], pts))
    reference = [
        ('lead.gain_db', 0, 'dB', 'linear', [(0, 0, -9), (1, 4000, -3)]),
        ('lead.gain_db', 0, 'dB', 'linear', [(2.5, 16000, -9), (3.5, 20000, -3)]),
        ('lead.bend.cents', 1, 'c', 'smooth', [(2.5, 16000, -25), (3.5, 20000, 50)]),
        ('lead.duck.attack_ms', 2, 'ms', 'linear', [(1, 4000, 5), (2.5, 16000, 25)]),
        ('band.delay.time_s', 0, 'beats', 'linear', [(1, 4000, 0.25), (2.5, 16000, 0.5)]),
        ('lead.pan', 1, '', 'linear', [(1, 4000, 0.25), (2.5, 16000, -0.25)]),
        ('beat.kick.send.air.gain_db', 0, 'dB', 'step', [(0, 0, -14), (1, 4000, -6), (2.5, 16000, -3)]),
        ('lead.send.trail.gain_linear', 2, '', 'smooth_step', [(2, 12000, 0), (2.5, 16000, 0.5), (3.75, 21000, 1)]),
        ('beat.kick.mute.gain_db', 0, 'dB', 'window', [(0, 0, 0), (0.25, 1000, 0),
                                                       (0.26, 1040, -18), (0.49, 1960, -18), (0.5, 2000, 0)]),
        ('lead.mute.gain_linear', 2, '', 'window', [(0, 0, 1), (0.25, 1000, 0), (0.75, 3000, 1)]),
    ]
    assert sorted(lanes) == sorted(reference), lanes
    for pad, notes in [('kick', [(0, 0.25, 36), (2.5, 0.25, 36)]), ('snare', [(0.25, 0.25, 38)])]:
        events = report['parts']['beat.' + pad]['events']
        actual = sorted((v['at'] / PPQ, v['dur'] / PPQ, tone['pitch']['Midi']) for e in events
                        for v in [e['Voicing']] for tone in v['tones'])
        assert actual == notes, (pad, actual)
    for occurrence, start in [('turn#1', 0), ('turn#2', 96000)]:
        note = cli.run('trace', '--node=lead', '--section=' + occurrence)
        assert (note['start'], note['end']) == (start, start + 12000)
        assert note['route'][0]['effective_gain_db'] == -9


def taps(cli):
    cli.sample('steady.wav', b'\x00\x20' * 22000)
    cli.score('piece taps\n' + CLOCK + '''
track source = note(C4, 3.5beats) -> sampler.zones([{path: "steady.wav", root: C4, one_shot: true}], attack_ms = 0ms, velocity_track = 0) -> fx.gain(-6dB) -> group, sends = {early: {pre: true, gain: 0dB}, late: 0dB}
bus early = -> master
bus late = -> master
bus group = [fx.gain(-6dB)] -> master @ -3dB, sends = {raw: {gain: 0dB, pre: true}, final: 0dB}
bus raw = -> master
bus final = -> master
automate source.gain_db: 0dB -> -12dB
automate source.send.late.invert = curve([[0, 0], [1, 1], [2.5, 0]], "step")
automate source.send.late.gain_linear = curve([[0, 1], [1, 0.5], [2.5, 1]], "smooth_step")
automate group.send.final.gain = curve([[0, 0dB], [2.5, -12dB]], "step")
automate group.send.final = curve([[1, -6dB], [1.5, -3dB]], "step")
mute source during window(0.25beats, 0.5beats, ramp = 0beats, silent = true)
''')
    _, audio = cli.export('taps', '--only=source,early,late,raw,final', '--format=wav', '--sample-rate=8000',
                          '--block-size=127', stems=True)
    dry, early, late, raw, final = [audio[n + '.wav'].cast('f')[::2] for n in
                                    ('source', 'bus_early', 'bus_late', 'bus_raw', 'bus_final')]
    # Device ramps advance in binary32 and snap to the exact target on
    # the last step. The accumulated difference is visible over 20k frames.
    db = 0.0
    cursor = 0
    for i in (999, 1000, 1999, 2000, 3999, 4000, 4016, 4032, 7999, 8000, 10000, 15999, 16000, 16016, 16032, 19000):
        assert early[i] > 0, ('missing pre-fader tap', i)
        while cursor < i:
            delta = c_float(c_float(-12 - db).value / (20000 - cursor)).value
            db = c_float(db + delta).value
            cursor += 1
        gain = 0 if 1000 <= i < 2000 else 10 ** (db / 20)
        # Tempo changes alter the beat at a frame, not the slope of the
        # performance's frame-domain ramp. Smooth steps glide for 4 ms.
        polarity = -1 if 4000 <= i < 16000 else 1
        linear = 1 - 0.5 * min(1, max(0, (i - 4000) / 32)) + 0.5 * min(1, max(0, (i - 16000) / 32))
        # Interleaved declarations: the first writes again at frame 16000.
        send = 0 if i < 4000 else -6 if i < 8000 else -3 if i < 16000 else -12
        for label, pcm, scale in [('track', dry, gain), ('post', late, gain * polarity * linear),
                                  ('bus input', raw, gain), ('bus output', final, gain * 10 ** ((send - 9) / 20))]:
            assert isclose(pcm[i] / early[i], scale, abs_tol=2e-6), (label, i, pcm[i] / early[i], scale)


def summing(cli):
    # A bias between the named gain insert and the output fader makes
    # putting the right gain on the wrong device audible.
    cli.sample('sum.wav', b'\x00\x10' * 5000)
    cli.score('piece summing\n' + SHORT + '''
patch bias() : Fx { out stereo(audio.in_l + 0.0625, audio.in_r + 0.0625) }
let sustained = sampler.zones([{path: "sum.wav", root: C4, one_shot: true}], attack_ms = 0ms, velocity_track = 0)
track first = note(C4) -> sustained -> band @ -6dB, sends = [{bus: "pair", gain: -3dB}, {bus: "pair", pre: true, gain: -9dB}]
track second = note(C4) -> sustained -> band
bus band = [fx.gain().id("out"), bias()] -> master, sends = [
    {bus: "raw", gain: 0dB, pre: true}, {bus: "twin", gain: -6dB, pre: true},
    {bus: "late", gain: 0dB}, {bus: "twin", gain: -12dB}
]
bus pair = -> master
bus raw = -> master
bus late = -> master
bus twin = -> master
automate band.in.gain_db: 0dB -> -12dB
automate band.in.pan = curve([[0.25, 50%], [0.75, -25%]], "step")
automate band.out.gain_db = curve([[0, 0dB], [0.5, -9dB]], "step")
automate band.gain_db = curve([[0, -3dB], [0.75, -6dB]], "step")
automate band.send.late = curve([[0, 0dB], [0.5, -6dB]], "step")
''')
    top = cli.run('eval')['topology']
    paths = {n['node_id']: n['path'] for n in top['devices']}
    assert [(paths[a['target_node']], a['param']) for a in top['automations']] == [
        ('band.in', 0), ('band.in', 1), ('band.out', 0), ('band', 0), ('band.send.late', 0)]
    events = cli.run('eval', '--events', *LOW)
    assert not events['unsupported']
    assert events['nodes']['band.in'] == [
        [0, 0, {'ParamSet': {'param': 0, 'value': 0}}],
        [0, 0, {'ParamLinearRamp': {'param': 0, 'target': -12, 'duration_frames': 4000}}],
        [1000, 1000 % 127, {'ParamSet': {'param': 1, 'value': 0.5}}],
        [3000, 3000 % 127, {'ParamSet': {'param': 1, 'value': -0.25}}],
        [4000, 4000 % 127, {'ParamSet': {'param': 0, 'value': -12}}]]
    sought = cli.run('eval', '--events', *LOW, '--frames=1250:1650')
    assert not sought['unsupported']
    assert sought['nodes']['band.in'] == [
        [1250, 0, {'ParamSet': {'param': 0, 'value': -3.75}}],
        [1250, 0, {'ParamLinearRamp': {'param': 0, 'target': -12, 'duration_frames': 2750}}],
        [1250, 0, {'ParamSet': {'param': 1, 'value': 0.5}}]]
    _, taps = cli.export('sums', *LOW, '--fresh', '--format=wav',
                         '--only=first,second,band,pair,raw,late,twin', stems=True)
    pcm = {name: data.cast('f') for name, data in taps.items()}
    db = 0.0
    for frame_no in range(4000):
        for channel in (0, 1):
            i = frame_no * 2 + channel
            base = pcm['second.wav'][i]
            assert base > 0
            direct = base * 10 ** (-6 / 20)
            balance = (1, 1) if frame_no < 1000 else (0.5, 1) if frame_no < 3000 else (1, 0.75)
            raw = (direct + base) * 10 ** (db / 20) * balance[channel]
            inserted = raw * (1 if frame_no < 2000 else 10 ** (-9 / 20)) + 0.0625
            output = inserted * 10 ** ((-3 if frame_no < 3000 else -6) / 20)
            for name, expected in (
                    ('first', direct), ('bus_raw', raw), ('bus_band', output),
                    ('bus_pair', direct * 10 ** (-3 / 20) + base * 10 ** (-9 / 20)),
                    ('bus_twin', raw * 10 ** (-6 / 20) + output * 10 ** (-12 / 20)),
                    ('bus_late', output * (1 if frame_no < 2000 else 10 ** (-6 / 20)))):
                actual = pcm[name + '.wav'][i]
                assert isclose(actual, expected, abs_tol=2e-6), (name, i, actual, expected)
        db = c_float(db + c_float(c_float(-12 - db).value / (4000 - frame_no)).value).value


def kit_trim(cli):
    cli.sample('hit.wav', b'\x00\x20' * 5000)
    cli.score('piece kits\n' + SHORT + '''
track plain = note(36) -> kit({kick: {path: "hit.wav", midi_note: 36}}) -> master
track compact = note(36) -> kit({kick: {path: "hit.wav", midi_note: 36}}, gain_db = -12dB, pan = 50%) -> master
track split = note(36) -> kit({kick: {path: "hit.wav", midi_note: 36, gain_db: -6dB, fx: [fx.gain()]}}, gain_db = -12dB, pan = 50%) -> master @ -3dB
automate split.kit_sum.gain_db = curve([[0, 0dB], [0.25, -9dB]], "step")
automate split.kit_sum.pan = curve([[0.5, -25%]], "step")
''')
    report = cli.run('eval', '--events', *LOW)
    assert not report['unsupported']
    nodes = report['nodes']
    assert 'compact.instrument' in nodes and 'split.kick.instrument' in nodes and 'split.instrument' not in nodes
    assert nodes['split.kit_sum'][-1] == [2000, 2000 % 127, {'ParamSet': {'param': 1, 'value': -0.25}}]
    _, taps = cli.export('kits', *LOW, '--fresh', '--format=wav', '--only=plain,compact,split,split.kick', stems=True)
    plain, compact, split, kick = [taps[n + '.wav'].cast('f') for n in ('plain', 'compact', 'split', 'split.kick')]
    for at in (32, 999, 1000, 1999, 2000, 3500):
        for channel in (0, 1):
            i = at * 2 + channel
            assert plain[i] > 0 and kick[i] > 0
            assert isclose(compact[i] / plain[i], (0.5, 1)[channel] * 10 ** (-12 / 20), abs_tol=2e-6)
            assert isclose(kick[i] / plain[i], 10 ** (-6 / 20), abs_tol=2e-6)
            pan = 0.75 if channel == 1 and at >= 2000 else 1
            assert isclose(split[i] / kick[i], pan * 10 ** ((-3 if at < 1000 else -12) / 20), abs_tol=2e-6)


def unrouted(cli):
    body = '''part played = note(C4)
part spare = note(E4)
track lead = played -> synth.studio() -> master
'''

    def warnings(report):
        return [w['message'] for w in report['warnings'] if w['code'] == 'W0312']

    cli.score('piece standalone\n' + SHORT + body)
    standalone = warnings(cli.run('eval'))
    assert len(standalone) == 1 and 'spare' in standalone[0], standalone
    # A member is a partial open even when there are no other route headers
    # to index. The same two files opened as a directory are authoritative.
    (cli.root / 'spine.mz').write_text('piece shared\n' + SHORT, encoding='utf-8')
    cli.score(body)
    assert not warnings(cli.run('eval'))
    full = subprocess.run([cli.exe, 'eval', '.', '--json'], cwd=cli.root, env=cli.env, check=True,
                          stdin=subprocess.DEVNULL, capture_output=True, timeout=30)
    assert warnings(json.loads(full.stdout)) == standalone

    # Aliasing an external score brings its patterns into the performance
    # without making its spare voices part of this project's routing contract.
    local = cli.root / 'player'
    local.mkdir()
    (cli.root / 'shared.mz').write_text('part spare = note(E4)\n', encoding='utf-8')
    for alias in (' as parts', ''):
        (local / 'piece.mz').write_text(
            f'use "../shared.mz"{alias}\npiece local\n' + SHORT +
            'part played = note(C4)\ntrack lead = played -> synth.studio() -> master\n', encoding='utf-8')
        for target in ('piece.mz', '.'):
            out = subprocess.run([cli.exe, 'eval', target, '--json'], cwd=local, env=cli.env, check=True,
                                 stdin=subprocess.DEVNULL, capture_output=True, timeout=30)
            report = json.loads(out.stdout)
            assert 'spare' in report['parts']
            assert warnings(report) == ([] if alias else standalone)


def parallel(cli):
    # Uneven routes force multiple joins: signal and detector, pre-fader
    # sends from a processed bus, a rack with its own dry/wet compensation,
    # then a master with lookahead. Compare every tap, not only the sum.
    cli.score('piece waves\n' + CLOCK + '''
patch lead() : Instrument {
  oversample(2)
  out stereo(osc.sine(note.freq) * env.adsr(2ms, 5ms, 85%, 100ms) * 0.25)
}
patch trim() : Fx { out stereo(audio.in_l * 0.8, audio.in_r * 0.7) }
part keys = stack([note(60, 2beats), note(67, 1.75beats).shift(0.125beats)])
track line = keys -> lead() -> [trim()] -> left_bus @ -4dB, sends = {air: -13dB}
track bass = note(40, 2beats) -> synth.studio() -> right_bus @ -5dB
track tick = note(72, 0.25beats) -> lead() -> right_bus @ -12dB
track pad = keys -> synth.studio() -> left_bus @ -7dB
bus left_bus = [fx.comp(sidechain = "tick"), trim()] -> master, sends = {air: {pre: true, gain: -6dB}}
bus right_bus = [rack([[trim()], [rack([[fx.limiter(lookahead_ms = 3ms)]])]], mix = 75%)] -> master
bus air = [fx.delay(time_s = 0.05s, mix = 1, feedback = 0.1)] -> master
bus master = [fx.limiter(lookahead_ms = 1ms)]
automate line.gain_db in turn: -6dB -> -18dB linear
automate line.send.air.gain_linear in gap: 30% -> 90% linear
automate right_bus.pan in gap: -50% -> 50% linear
''')
    for block, mode in ((127, ()), (503, ('--interpreted',))):
        flags = ('--no-daemon', '--fresh', '--profile', '--buses', '--format=wav',
                 '--sample-rate=8000', f'--block-size={block}', '--frames=503:19019', *mode)
        for trial, width in enumerate((1, 2, 4, 4)):
            cli.env['BLOOD_THREADS'] = str(width)
            report, audio = cli.export(f'waves-{block}-{trial}', *flags, stems=True)
            assert report['latency'] >= 32 and report['lost'] == 0
            assert all(max(map(abs, pcm.cast('f'))) > 0 for pcm in audio.values()), audio.keys()
            counts = [{k: v for k, v in row.items() if k != 'ns'} for row in report['profiles']]
            assert all(row['frames'] == report['end'] + report['latency'] for row in counts)
            if width == 1:
                serial, profiles = audio, counts
            else:
                assert counts == profiles, (block, width, counts)
                assert audio.keys() == serial.keys()
                for name, pcm in audio.items():
                    assert pcm == serial[name], (block, width, trial, name)
    del cli.env['BLOOD_THREADS']


def implicit_instruments(cli):
    parts = '''piece duo
meter 1/4
tempo 120bpm
form a:1
tail 0s
part slow : Mono = note(52, 0.75beats)
part high = note(84, 0.25beats).shift(0.5beats)
bus master = [gain(-3dB)]
'''
    cli.score(parts)
    report = cli.run('eval')
    assert not report['topology']['tracks']
    assert report['track_performances'] == {'slow': 'slow/generic', 'high': 'high/generic'}
    flags = ('--sample-rate=8000', '--block-size=127')
    _, default = cli.export('auto', *flags)
    cli.score(parts + '''track high = high -> synth.studio() -> master @ -3dB
track slow = slow -> synth.studio() -> master @ -3dB
''')
    _, explicit = cli.export('explicit', *flags)
    assert max(explicit.cast('f')) > 1e-4
    assert default == explicit, 'implicit synth, part voice policy or master chain differs'


if __name__ == '__main__':
    if not __debug__ or len(sys.argv) != 2:
        raise SystemExit('usage: python3 tools/check-routing-compat.py build/bmz (assertions required)')
    with tempfile.TemporaryDirectory(prefix='bmz-routing-', dir='/tmp') as directory:
        cli = Cli(Path(directory), Path(sys.argv[1]).resolve(strict=True))
        graph(cli)
        taps(cli)
        summing(cli)
        kit_trim(cli)
        parallel(cli)
        implicit_instruments(cli)
        unrouted(cli)
    print('Routing passed: graph, kits, sidechains, clock, control slots, mute, sends and serial/parallel PCM')
