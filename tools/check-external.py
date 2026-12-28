#!/usr/bin/env python3
"""Qualify score-to-worker audio with the repository's two isolated probes."""

from bisect import bisect_right
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
import json
import os
from pathlib import Path
import runpy
import select
import shlex
import shutil
import socket
import struct
import subprocess
import sys
import tempfile


record = runpy.run_path(str(Path(__file__).with_name('check-record.py')))
Cli = record['Cli']
FLAGS = ('--no-daemon', '--fresh', '--profile', '--sample-rate=8000')
SCORE = '''piece outside
meter 7/4
tempo 97bpm
form a:1
tail 0s
part line in a : Poly { score { | c4:q@cc(1,50%)@ks(C2)@bend(-30c) d4:q r:w r:q | } }
patch detector() { out stereo(0, 0.25) }
track key = line -> detector() -> master @ 0dB
track lead = line -> {fmt}("lead_voice", p7 = 0.75) -> plugin("aux", id = "room", sidechain = "key", params = {Gain: 0.25}) -> master @ 0dB
automate lead.room.Gain = curve([[0, 0.25], [0.25beats, 0.75]], "step")
'''


def rejected(cli, *, fault='', words):
    output = cli.root / 'rejected.wav'
    output.unlink(missing_ok=True)
    result = subprocess.run([cli.exe, 'render', 'song.mz', '--no-daemon', '--fresh', '--json', '-o', output],
                            cwd=cli.root, env=cli.env | {'BMZ_PROBE_FAULT': fault}, input=b'',
                            capture_output=True, timeout=20)
    detail = (result.stdout + result.stderr).decode().lower()
    assert 0 < result.returncode < 128 and not output.exists(), (fault, result.returncode, detail)
    assert all(word in detail for word in words), detail


def swapped_module(cli, module, config, settings):
    # Swap at worker exec: after score preparation, before the first command.
    # Both images are valid modules of identical size. An ELF constructor
    # witnesses even a dlopen that never gets as far as factory discovery.
    original = module / 'Contents/x86_64-linux/Probe.so' if module.is_dir() else module
    alias = cli.root / ('Renamed' + module.suffix)
    target = alias / 'Contents/x86_64-linux/Other.so' if module.is_dir() else alias
    target.parent.mkdir(parents=True, exist_ok=True)
    image = original.read_bytes()
    target.write_bytes(image + b'A')
    replacement = cli.root / 'replacement'
    replacement.write_bytes(image + b'B')
    config.write_text(json.dumps({k: entry | {'path': str(alias)} for k, entry in settings.items()}))
    witness = cli.root / 'loaded'
    cli.env['BMZ_PROBE_LOADED'] = str(witness)
    worker = cli.root / 'bmz-host'
    real = worker.rename(cli.root / 'bmz-host.real')
    try:
        worker.write_text('#!/bin/sh\nset -eu\n' + shlex.join(['mv', str(replacement), str(target)]) +
                          '\nexec ' + shlex.quote(str(real)) + '\n')
        worker.chmod(0o700)
        rejected(cli, words=['plugin', 'module changed'])
        assert not replacement.exists() and not witness.exists(), 'replacement executed before verification'
    finally:
        real.replace(worker)
    # A fresh preparation now fingerprints the new image and proves the
    # constructor witness works, including the noncanonical VST3 file name.
    cli.export('reloaded', *FLAGS)
    assert witness.read_text().count('loaded') >= 2
    del cli.env['BMZ_PROBE_LOADED']
    config.write_text(json.dumps(settings))


def timeline(cli, fmt):
    # Read the playing callbacks from each receiving ABI independently. The
    # preview starts inside the second 4/4 bar, without seeing the 3/4 opener.
    vst = fmt == 'vst3'
    (cli.root / 'mode.raw').write_bytes(struct.pack('<dd', .5, .625 if vst else 1.))
    base = f'''piece timeline
meter 3/4, middle: 4/4, closing: 5/8
tempo 120bpm
form opening:1 middle:2 closing:2
tail 1.5s
track lead = note(A4, 16beats) -> {fmt}("lead_voice", p8 = 0.375) -> plugin("aux", id = "room", state = "mode.raw") -> master @ 0dB
'''
    cli.score(base + f'automate lead.instrument.p8 = curve([[1beats, {5 if vst else 2}]])\n')
    rejected(cli, words=['automation', 'p8', 'outside'])
    if vst:
        # A 256-frame linear ramp crosses half-steps 64 and 192 samples in.
        cli.score(base + '''automate lead.instrument.p8 = curve([[1beats, 2], [2beats, 1], [3beats, 4], [7beats, 0], [11beats, 3]], "step")
automate lead.room.Mode = curve([[1beats, 2], [1.064beats, 4]], "linear")
''')
        initial = {'synth': .375, 'effect': .625}
        moves = {'synth': [(4000, .5), (8000, .25), (12000, 1.), (28000, 0.), (44000, .75)],
                 'effect': [(4000, .5), (4064, .75), (4192, 1.)]}
    else:
        cli.score(base + '''automate lead.instrument.p8 = curve([[1beats, 1], [3beats, 0], [7beats, 1]], "step")
automate lead.room.Mode = curve([[1beats, 0], [2beats, 0.5], [3beats, 0]], "step")
''')
        initial = {'synth': 0., 'effect': 1.}
        moves = {'synth': [(4000, 1.), (12000, 0.), (28000, 1.)],
                 'effect': [(4000, 0.), (8000, 1.), (12000, 0.)]}
    edges = [0, 12000, 28000, 44000, 54000, 64000, 74000, 84000]
    reference = None
    for block, seek in ((127, False), (5003, False), (5003, True)):
        label = f'timeline-{block}-{seek}'
        directory = cli.root / label
        directory.mkdir()
        cli.env.update(BMZ_PROBE_EVENTS=str(directory), BMZ_PROBE_FAULT='timeline')
        section = ('--section=closing', '--preview') if seek else ()
        report, audio = cli.export(label, *FLAGS, f'--block-size={block}', *section)
        assert report['lost'] == 0, report['profiles']
        origin = report['pre_roll_origin'] if seek else 0
        if seek:
            assert edges[2] < origin < edges[3], report
        elif reference is None:
            reference = audio
            assert report['end'] == 76000, report
            if vst:
                samples = audio.cast('f')
                assert any(samples[7800:8000]) and not any(samples[8000:8128]) and any(samples[8128:8300])
        else:
            record['same'](audio, reference, 'discrete automation across uneven quanta')
        seen = set()
        for path in directory.glob('*.events'):
            rows = [line.split() for line in path.read_text().splitlines()]
            role = rows[1][3]
            assert role in initial and role not in seen, (label, rows[:2])
            seen.add(role)
            assert rows[0][3] == 'origin' and float(rows[0][7]) == initial[role], rows[:2]
            cursor, changes = origin, []
            for row in rows[1:]:
                start, size, offset = map(int, row[:3])
                assert 0 <= offset < size <= min(block, 4096), row
                if row[3] == 'param' and float(row[8]) == 8:
                    changes.append((start + offset, float(row[7])))
                if row[3] != role:
                    continue
                bar = bisect_right(edges, start) - 1
                meter = (3, 4) if not bar else (4, 4) if bar <= 2 else (5, 8)
                assert start == cursor and start + size <= edges[bar + 1], (label, cursor, row)
                assert tuple(map(int, row[4:7])) == (*meter, -1 if vst else bar), row
                assert abs(float(row[7]) - start / 4000) < 1e-9 and float(row[8]) == edges[bar] / 4000, row
                cursor += size
            assert cursor == report['end'], (label, cursor, report['end'])
            expected = moves[role]
            if seek:
                held = next(v for at, v in reversed(expected) if at < origin)
                expected = [(origin, held)] + [(at, v) for at, v in expected if at >= origin]
            assert changes == expected, (label, role, changes, expected)
        assert seen == initial.keys(), (label, seen)
    del cli.env['BMZ_PROBE_EVENTS'], cli.env['BMZ_PROBE_FAULT']


def qualify(cli, build, fmt):
    module = (build / 'host' / 'fixtures' / ('Probe.' + fmt)).resolve(strict=True)
    config = cli.root / 'plugins.json'
    settings = {'lead_voice': {'path': str(module), 'class': 'Probe Synth', 'params': {'Gain': 0.125},
                               'bend_range': {'up': 2, 'down': 4}},
                'aux': {'path': str(module), 'class': 'Probe Effect'}}
    config.write_text(json.dumps(settings))
    score = SCORE.replace('{fmt}', fmt)
    cli.score(score)
    # Neither structural checks nor inventory may start a host or load a module.
    worker = cli.root / 'bmz-host'
    witness = cli.root / 'loaded'
    cli.env['BMZ_PROBE_LOADED'] = str(witness)
    worker.write_text('#!/bin/sh\ntouch "$BMZ_PROBE_LOADED"\nexit 1\n')
    worker.chmod(0o700)
    cli.run('check', '--no-daemon')
    cli.run('check', '--inventory', '--no-daemon')
    assert not witness.exists()
    shutil.copy2(build / 'bmz-host', worker)
    swapped_module(cli, module, config, settings)
    cli.env['BMZ_PROBE_FAULT'] = 'transport'
    flags = (*FLAGS, '--only=lead')
    report, first = cli.export('small', *flags, '--block-size=127')
    _, large = cli.export('large', *flags, '--block-size=5003')
    assert first == large, 'audio changed across uneven host quanta'
    profiles = {p['path']: p for p in report['profiles']}
    for path in ('lead.instrument', 'lead.room'):
        profile = profiles[path]
        assert profile['backend'] == fmt and profile['frames'] == report['frames'], profile
        assert profile['tail'] == 32 and profile['lost'] == 0, profile
    # The probe adds a quarter of the detector, and no dry key. The named
    # automation increases the right and left synth components threefold.
    samples = first.cast('f')
    for frame in (10, 126, 127, 2000, 3801):
        delta = samples[frame * 2 + 1] - samples[frame * 2]
        assert abs(delta - 0.0625) < 1e-6, (frame, delta)
    early = max(map(abs, samples[0:2000:2]))
    later = max(map(abs, samples[3000:7000:2]))
    assert early > 0.01 and abs(later / early - 3) < 0.01, (early, later)
    # Each fixture advertises 19 frames without delaying its own samples:
    # the engine must drain both delays in addition to the requested form.
    cli.env['BMZ_PROBE_FAULT'] = 'latency'
    delayed, data = cli.export('aligned', *flags)
    assert delayed['latency'] == 38 and delayed['frames'] == report['frames']
    assert data.cast('f')[0:100:2] == samples[76:176:2]
    # The instrument grows from zero to three frames; the insert falls
    # from 39 to six after its second stationary block. Both really delay
    # their audio, so the entire automated, sidechained mix must null.
    cli.env['BMZ_PROBE_FAULT'] = 'settle'
    for block in (127, 5003):
        settled, actual = cli.export(f'settled-{block}', *flags, f'--block-size={block}')
        assert settled['latency'] == 9 and settled['frames'] == report['frames'], settled
        record['same'](actual, first, 'startup delay compensation')
    rejected(cli, fault='unsettled', words=['plugin', 'did not settle'])
    rejected(cli, fault='live-change', words=['lead.room', 'latency changed', 'exact rendering'])
    cli.env['BMZ_PROBE_FAULT'] = 'restart'
    restarted, _ = cli.export('restart', *flags)
    assert restarted['restarts'] >= 2, restarted['profiles']
    del cli.env['BMZ_PROBE_FAULT']
    cli.run('check', '--audio', '--no-daemon')
    _, stems = cli.export('stems', *flags, '--format=wav', stems=True)
    assert len(stems) == 1 and next(iter(stems.values())) == first
    rejected(cli, fault='process', words=['plugin', 'crash'])
    cli.score(score.replace('room.Gain', 'room.Unknown'))
    rejected(cli, words=['unknown', 'room'])
    expresser = score.replace('track lead = line', 'track lead = note(C4, 2beats).express(pressure = 0.25)')
    cli.score(expresser)
    clean, pressure = cli.export('pressure', *flags)
    assert clean['lost'] == 0
    cli.score(expresser.replace('pressure = 0.25', 'pressure = 1.0'))
    _, normal = cli.export('full-pressure', *flags)
    fg = pressure.cast('f')[::2]
    assert max(map(abs, fg)) > 0.01
    if fmt == 'clap':
        assert max(abs(4 * a - b) for a, b in zip(fg, normal.cast('f')[::2], strict=True)) < 1e-6
    else:
        assert pressure == normal, 'VST3 must not convert an expression lane into polyphonic key pressure'
    # Note metadata does not address a plugin knob, even if names match.
    cli.score(expresser.replace('(pressure = 0.25)', '({ unknown_control: 0.25, Gain: 0.25 })'))
    ignored, unchanged = cli.export('metadata', *flags)
    assert ignored['lost'] == 0 and unchanged == normal, ignored['profiles']
    cli.score(expresser.replace('pressure = 0.25', 'volume = 0.25'))
    quieter, quarter = cli.export('volume', *flags)
    assert quieter['lost'] == 0
    assert max(abs(4 * a - b) for a, b in zip(quarter.cast('f')[::2], normal.cast('f')[::2], strict=True)) < 1e-6
    # Both probes now emit the actual note pair on their output port.
    # The audio-only route has no consumer for either returned event.
    cli.env['BMZ_PROBE_FAULT'] = 'note-output'
    missing, echoed = cli.export('unrouted', *flags)
    del cli.env['BMZ_PROBE_FAULT']
    assert echoed == quarter and missing['lost'] == 2 and not missing['reviewable'], missing['profiles']
    assert missing['input_coverage'] == 'unverified'
    assert {p['path']: p['lost'] for p in missing['profiles'] if p['lost']} == {'lead.instrument': 2}
    assert any('lead.instrument' in w and 'lost 2' in w for w in missing['warnings']), missing['warnings']
    timeline(cli, fmt)
    # A raw component state is restored before alias/score settings. Replace
    # it under the same path; both formats must follow the new bytes.
    settings['lead_voice'].pop('params')
    settings['lead_voice']['state'] = 'voice.raw'
    config.write_text(json.dumps(settings))
    cli.score(score.replace(', p7 = 0.75', ''))
    state = cli.root / 'voice.raw'
    state.write_bytes(struct.pack('<dd', .25, 0))
    _, soft = cli.export('soft', *flags)
    state.write_bytes(struct.pack('<dd', .5, 0))
    _, loud = cli.export('loud', *flags)
    quiet = soft.cast('f')[::2]
    assert max(map(abs, quiet)) > .01
    assert max(abs(2 * a - b) for a, b in zip(quiet, loud.cast('f')[::2], strict=True)) < 1e-6
    state.write_bytes(b'invalid component')
    rejected(cli, words=['plugin', 'state'])
    state.unlink()
    rejected(cli, words=['plugin', 'voice.raw'])
    _, selected = cli.export('independent', '--no-daemon', '--sample-rate=8000', '--only=key')
    assert selected.cast('f')[1] == .25


def rendezvous(cli, crash, *, startup=False):
    # No elapsed-time test. Require concurrent creation before any audio,
    # or pairs of simultaneous process callbacks in graph dependency order.
    path = cli.root / ('start.sock' if startup else 'crash.sock' if crash else 'mix.sock')
    cli.env['BMZ_PROBE_RENDEZVOUS'] = str(path)
    if startup:
        cli.env['BMZ_PROBE_STARTUP'] = '1'
    with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as server, \
            ThreadPoolExecutor(1) as pool, ExitStack() as clients:
        server.bind(str(path))
        server.listen(4)
        server.settimeout(5)
        if crash:
            failed = 'reed.instrument' if startup else 'brass.tint'
            render = pool.submit(rejected, cli, fault='settle', words=['plugin', failed, 'crash'])
        else:
            render = pool.submit(cli.export, 'concurrent', *FLAGS, '--block-size=127')
        workers = {}
        levels = ((b'Cs', b'Vs', b'Ce', b'Ve'),) if startup else ((b'Cs', b'Vs'), (b'Ce', b'Ve'))
        for expected in levels:
            pair = {}
            for _ in expected:
                conn = clients.enter_context(server.accept()[0])
                conn.settimeout(2)
                tag = conn.recv(2)
                assert tag in expected and tag not in pair, (tag, expected)
                pid, _, _ = struct.unpack('3i', conn.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
                assert pid not in workers, workers
                fd = os.pidfd_open(pid)
                clients.callback(os.close, fd)
                workers[pid] = fd
                pair[tag] = (conn, fd)
            if crash and b'Ve' in pair:
                # At setup, fail both sources in reverse order: the earlier
                # score route must win, and both healthy effects must close.
                for tag in ((b'Vs', b'Cs') if startup else (b'Ve',)):
                    victim, fd = pair.pop(tag)
                    victim.sendall(b'x')
                    assert select.select([fd], [], [], 1)[0], 'worker did not exit'
            for conn, _ in pair.values():
                conn.sendall(b'r')
        result = render.result()
        exited = select.select(list(workers.values()), [], [], 0)[0]
        assert len(exited) == 4, ('leaked host workers', [pid for pid, fd in workers.items() if fd not in exited])
        return result


def parallel_rig(cli, build):
    shutil.copy2(build / 'bmz-host', cli.root / 'bmz-host')
    aliases = {}
    for fmt in ('clap', 'vst3'):
        module = str((build / 'host' / 'fixtures' / ('Probe.' + fmt)).resolve(strict=True))
        aliases[fmt + '_voice'] = {'path': module, 'class': 'Probe Synth'}
        aliases[fmt + '_fx'] = {'path': module, 'class': 'Probe Effect'}
    (cli.root / 'plugins.json').write_text(json.dumps(aliases))
    cli.env.update(BLOOD_THREADS='1', BMZ_PROBE_FAULT='settle')


def parallel_chains(cli, build):
    parallel_rig(cli, build)
    cli.score('''piece crossing
meter 1/4
tempo 120bpm
form a:1
tail 0s
track reed = note(A4, 1beats) -> clap("clap_voice") -> winds @ 0dB, pan = -100%
track horn = note(C4, 1beats) -> vst3("vst3_voice") -> brass @ 0dB, pan = 100%
bus winds = [plugin("clap_fx", id = "bloom", sidechain = "horn", params = {Gain: 0.25}), fx.gain(-6dB)] -> master
bus brass = [plugin("vst3_fx", id = "tint", sidechain = "reed", params = {Gain: 0.5}), fx.gain(-6dB)] -> master
automate winds.bloom.Gain = curve([[0, 0.25], [0.25beats, 0.75]], "step")
''')
    serial, reference = cli.export('serial', *FLAGS, '--block-size=127')
    cli.env['BLOOD_THREADS'] = '4'
    parallel, actual = rendezvous(cli, crash=False)
    record['same'](actual, reference, 'parallel hosted chains')
    # Each hard-panned voice also feeds the opposite bus at 1/4. Only the
    # left total changes, from 1/4 + 1/4 to 3/4 + 1/4 at sample 1000.
    samples = actual.cast('f')
    for channel, ratio in enumerate((2, 1)):
        early = max(map(abs, samples[channel:1800:2]))
        later = max(map(abs, samples[2200 + channel:4000:2]))
        assert early > .01 and abs(later / early - ratio) < .01, (channel, early, later)

    def profiles(report):
        return [{k: v for k, v in row.items() if k != 'ns'} for row in report['profiles']]

    assert profiles(serial) == profiles(parallel), (serial['profiles'], parallel['profiles'])
    assert serial['latency'] == parallel['latency'] == 9 and parallel['lost'] == 0
    rows = {p['path']: p for p in parallel['profiles']}
    for path, backend, latency in (('reed.instrument', 'clap', 3), ('horn.instrument', 'vst3', 3),
                                   ('winds.bloom', 'clap', 6), ('brass.tint', 'vst3', 6)):
        row = rows[path]
        assert (row['backend'], row['latency'], row['tail']) == (backend, latency, 32), row
        assert row['frames'] == parallel['frames'] + parallel['latency'], row
    rendezvous(cli, crash=True)
    rendezvous(cli, crash=True, startup=True)
    assert not (cli.root / 'rejected.wav.partial').exists()


def parallel_returns(cli, build):
    # The direct insert must overlap the return, even though only the
    # return has to wait for an upstream submix and two hosted voices.
    parallel_rig(cli, build)
    cli.score('''piece returns
meter 1/4
tempo 120bpm
form a:1
tail 0s
track reed = note(A4, 1beats) -> clap("clap_voice") -> pair
track horn = note(C4, 1beats) -> vst3("vst3_voice") -> pair
bus pair = [fx.gain(-6dB)] -> group
bus group = [plugin("clap_fx")] -> master
track lead = note(E4, 1beats) -> synth.studio() -> [plugin("vst3_fx")] -> master
''')
    _, reference = cli.export('serial', *FLAGS, '--block-size=127')
    cli.env['BLOOD_THREADS'] = '4'
    _, actual = rendezvous(cli, crash=False)
    record['same'](actual, reference, 'independent track and return inserts')


if __name__ == '__main__':
    binary = Path(sys.argv[1]).resolve(strict=True)
    for name in ('clap', 'vst3'):
        with tempfile.TemporaryDirectory(prefix='bmz-external-') as directory:
            qualify(Cli(Path(directory), binary), binary.parent, name)
    with tempfile.TemporaryDirectory(prefix='bmz-parallel-') as directory:
        parallel_chains(Cli(Path(directory), binary), binary.parent)
    with tempfile.TemporaryDirectory(prefix='bmz-returns-') as directory:
        parallel_returns(Cli(Path(directory), binary), binary.parent)
    print('Hosted instruments, inserts, transport, state and failure isolation passed')
