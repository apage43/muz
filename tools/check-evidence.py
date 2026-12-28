#!/usr/bin/env python3
"""Verify audio evidence in private roots, using the built CLI and host probe."""

import fcntl
import json
import os
from pathlib import Path
import resource
import runpy
import shutil
import signal
import subprocess
import sys
import tempfile


# Use the same independent RIFF/float reader and isolated environment as R2.
record = runpy.run_path(str(Path(__file__).with_name('check-record.py')))
Cli, LOW, same = (record[k] for k in ('Cli', 'LOW', 'same'))

RAMP = '''piece receipt
meter 1/4
tempo 120bpm
form a:1
tail 0s
part line in a : Poly = stack(note(C4, 0.09375beats, gate = 1.0).express({volume: [[0,0],[0.75,0.75]]}), note(D4, 1beats).at(0.046875beats))
track air = line -> synth.woodwind() -> master
'''
LONG_RAMP = RAMP.replace('[0.75,0.75]', '[1.00,1.00]')


def cache_file(cli, proof, store='checkpoints'):
    return cli.root / 'XDG_CACHE_HOME' / 'bmz' / store / (proof['key'] + '.bmzpcm')


def corrupt(path, at):
    with path.open('r+b') as f:
        f.seek(at)
        value, = f.read(1)
        f.seek(at)
        f.write(bytes([value ^ 1]))


def decision(report, path):
    return next(r for r in report['cache']['stems'] if r['path'] == path)


def ramp_edit(cli, tag, before, after, *, stems=False, sliced=False):
    # Prime both the checkpoint and the private native stem with *only*
    # the other score. Never let a correct prior generation mask a bad hit.
    flags = ('--no-daemon', '--sample-rate=48000', '--format=wav' if stems else '--receipt')
    span = ('--frames=127:2003',) if sliced else ()

    def capture(label, *args, cold=False):
        report, data = cli.export(f'ramp-{tag}-{label}', *flags, *args, hz=48000, stems=stems, cold=cold)
        if stems:
            assert set(data) == {'air.wav'}
            data = data['air.wav']
        return report, data

    env = cli.env
    try:
        cli.env = dict(env, XDG_CACHE_HOME=tempfile.mkdtemp(dir=cli.root))
        cli.score(before)
        seed, full = capture('seed')
        assert seed['frames'] == 24000 and seed['cache']['status'] == 'miss' and seed['cache']['stored']
        stem = decision(seed, 'air')
        assert stem['kind'] == 'native_stem' and stem['status'] == 'miss' and stem['stored'], stem
        repeat, old = capture('repeat', *span)
        assert repeat['cache']['status'] == 'hit' and not repeat['cache']['prefix_reused'], repeat
        same(old, full[127 * 8:2003 * 8] if sliced else full, tag + ' unchanged')

        cli.score(after)
        warm, data = capture('warm', *span)
        assert warm['identity']['source_sha256'] != seed['identity']['source_sha256']
        assert warm['realization_sha256'] != seed['realization_sha256'], warm
        assert warm['cache']['status'] == 'miss' and 'performance_changed' in warm['cache']['reasons'], warm
        replacement = decision(warm, 'air')
        assert replacement['status'] == 'miss' and replacement['key'] != stem['key'], replacement
        assert data != old, tag
        cold, independent = capture('cold', *span, cold=True)
        fresh, replay = capture('fresh', *span, '--fresh')
        assert cold['cache']['status'] == 'miss' and fresh['cache']['status'] == 'fresh'
        assert cold['realization_sha256'] == fresh['realization_sha256'] == warm['realization_sha256']
        same(data, independent, tag + ' cold')
        same(data, replay, tag + ' fresh')
    finally:
        cli.env = env


def isolated_pad(cli):
    cli.sample('level.wav', b'\x00\x60' * 8000)
    hit = 'note(36, 0.001beats, gate = 0.015).express({volume: [[0,0.5],[0.5,0.75],[1,1]]})'
    source = '''piece isolated
meter 1/4
tempo 120bpm
form a:1
tail 0s
part line in a : Poly = %s
track beat = line -> kit({kick: {path: "level.wav", midi_note: 36, one_shot: true}, snare: {path: "level.wav", midi_note: 38}}) -> master
''' % hit
    timed = (source.replace('midi_note: 36', 'midi_note: 36, choke_group: 2')
             .replace('midi_note: 38', 'midi_note: 78')
             .replace(hit, 'stack(note(36, 1beats), note(78, 0.1beats).shift(0.25beats))'))

    def capture(tag, *args):
        proof, files = cli.export('pad-' + tag, *LOW, '--no-daemon', '--only=beat.kick', '--format=wav', *args, stems=True)
        return proof, files['beat.kick.wav']

    for tag, before, after in [
        ('expand', source, source.replace('midi_note: 38', 'midi_note: 38, fx: [fx.gain()]')),
        ('choke', timed, timed.replace('midi_note: 78', 'midi_note: 78, choke_group: 2')),
    ]:
        cli.score(before)
        seed, old = capture(tag + '-seed')
        repeat, same_audio = capture(tag + '-repeat')
        assert repeat['cache']['status'] == 'hit'
        same(old, same_audio, tag + ' unchanged')
        cli.score(after)
        warm, actual = capture(tag + '-warm')
        assert warm['cache']['status'] == 'miss' and warm['cache']['key'] != seed['cache']['key']
        assert decision(seed, 'beat.kick')['key'] != decision(warm, 'beat.kick')['key']
        _, fresh = capture(tag + '-fresh', '--fresh')
        same(actual, fresh, tag + ' updated pad')
        assert old != fresh, tag


def scheduled_controls(cli):
    # Both curves reach 0.5 at takeover in continuous time. Only the first
    # endpoint falls between frames at 48 kHz (1687.5 rounded to 1688).
    for direction, before, after in [('ab', RAMP, LONG_RAMP), ('ba', LONG_RAMP, RAMP)]:
        for mode, stems in [('mix', False), ('stems', True)]:
            ramp_edit(cli, f'{direction}-{mode}', before, after, stems=stems)
            ramp_edit(cli, f'{direction}-{mode}-slice', before, after, stems=stems, sliced=True)
    ramp_edit(cli, 'distinct', RAMP, RAMP.replace('[0.75,0.75]', '[1.00,0.80]'))
    ramp_edit(cli, 'duration', RAMP.replace('[0.75,0.75]', '[0.125,0.5]'),
              RAMP.replace('[0.75,0.75]', '[0.25,0.5]'))

    def render(name, *args, hz=48000):
        return cli.export('curve-' + name, '--no-daemon', f'--sample-rate={hz}', '--receipt', *args, hz=hz)

    cli.score(RAMP)
    seed, _ = render('seed')
    edge, _ = render('edge', '--block-size=125')  # 1125 is exactly nine blocks.
    lower, low = render('lower', hz=32000)
    assert edge['cache']['status'] == lower['cache']['status'] == 'miss'
    assert len({r['cache']['key'] for r in (seed, edge, lower)}) == 3
    assert len({decision(r, 'air')['key'] for r in (seed, edge, lower)}) == 3
    cli.score(LONG_RAMP)
    changed, actual = render('changed', '--block-size=125')
    assert changed['cache']['status'] == 'miss' and decision(changed, 'air')['status'] == 'miss'
    _, expected = render('edge-live', '--block-size=125', '--fresh')
    same(actual, expected, 'takeover at the block edge')
    # At 32 kHz the two endpoints and takeover are all integral. A change
    # in the *written* endpoint alone is not a change in performance.
    equal, data = render('equal', hz=32000)
    assert equal['cache']['status'] == 'hit' and equal['realization_sha256'] == lower['realization_sha256']
    _, live = render('lower-live', '--fresh', hz=32000)
    same(data, low, 'same effective ramp')
    same(data, live, 'same effective ramp live')

    # The final segment starts at 1124.775 frames, rounded onto takeover.
    # The receiver never sees it, even if the continuous target changes.
    erased = RAMP.replace('[0.75,0.75]', '[0.4999,0.5],[1,0.8]')
    cli.score(erased)
    earlier, original = render('erased')
    cli.score(erased.replace('[1,0.8]', '[1,1]'))
    later, data = render('erased-edit')
    assert later['cache']['status'] == 'hit' and later['realization_sha256'] == earlier['realization_sha256']
    _, live = render('erased-live', '--fresh')
    same(data, original, 'erased segment')
    same(data, live, 'erased segment live')

    # The changed segment starts at frame 563, not at the physical voice's
    # attack or the ramp endpoint. Only a prefix clear of lookahead can hit.
    cli.score(RAMP.replace('[0,0]', '[0,0],[0.25,0.25]'))
    _, full = render('prefix', '--block-size=127')
    cli.score(LONG_RAMP.replace('[0,0]', '[0,0],[0.25,0.25]'))
    safe, head = render('head', '--block-size=127', '--frames=1:400')
    assert safe['cache']['status'] == 'hit' and safe['cache']['prefix_reused'], safe
    same(head, full[8:400 * 8], 'unchanged ramp prefix')
    hit, body = render('body', '--block-size=127', '--frames=400:2003')
    assert hit['cache']['status'] == 'miss' and body != full[400 * 8:2003 * 8], hit
    _, live = render('body-live', '--block-size=127', '--frames=400:2003', '--fresh')
    same(body, live, 'changed ramp inside the slice')


def solo_end(cli):
    cli.sample('pulse.wav', b'\x00\x20' * 40)
    score = '''piece quiet
meter 1/4
tempo 120bpm
form a:1
track pulse = note(C4, 0.25beats) -> sampler.zones([{path: "pulse.wav", root: C4}], attack_ms = 0ms) -> master
track omitted = note(D4, 0.5beats, gate = 1.0) -> synth.studio() -> master
'''
    flags = (*LOW, '--only=pulse', '--no-daemon', '--receipt')
    cli.score(score)
    short, pcm = cli.export('solo-short', *flags)
    assert short['frames'] == 8000 and any(pcm)
    cli.score(score.replace('D4', 'F4'))
    pitch, unchanged = cli.export('solo-pitch', *flags)
    assert pitch['cache']['status'] == 'hit'
    same(unchanged, pcm, 'excluded pitch')
    # A release exactly at form end delays the half-second quiet hold by
    # one frame. The excluded route affects length, not the audible stem.
    cli.score(score.replace('0.5beats', '1beats'))
    longer, data = cli.export('solo-last-off', *flags)
    assert longer['cache']['status'] == 'miss' and longer['frames'] == 8001, longer
    assert decision(longer, 'pulse')['status'] == 'hit'
    _, fresh = cli.export('solo-live', *flags, '--fresh')
    same(data, fresh, 'excluded last note-off')
    same(data[:-8], pcm, 'solo samples before quiet hold ends')
    cli.score(score)
    restored, data = cli.export('solo-restored', *flags)
    assert restored['cache']['status'] == 'miss'
    same(data, pcm, 'shorter excluded note')


def opaque(cli, build):
    # Only this repository's isolated test plugin; never scan installed ones.
    probe = (build / 'host' / 'fixtures' / 'Probe.clap').resolve(strict=True)
    shutil.copy2(build / 'bmz-host', cli.root / 'bmz-host')
    config = cli.root / 'plugins.json'
    config.write_text(json.dumps({'probe': {'path': str(probe), 'class': 'org.bmz.probe.synth'}}))
    score = '''piece performance
meter 1/4
tempo 120bpm
form a:1 b:1
tail 0s
track lead = note(C4, 2beats) -> clap("probe", p7 = 0.5) -> master
'''
    cli.score(score)
    take, pcm = cli.export('opaque', '--receipt', hz=48000)
    stem = decision(take, 'lead')
    assert stem['kind'] == 'plugin_stem' and stem['stored'] and any(pcm), take
    assert take['repeatability'] == 'opaque_execution' and not take['reviewable']
    assert take['review_reasons'] == ['opaque_processor'] and take['cache']['reasons'] == ['opaque_processor']
    assert take['input_coverage'] == 'declared_inputs' and take['warnings']
    measured = subprocess.run([cli.exe, 'measure', 'opaque.wav', '--json'], cwd=cli.root, env=cli.env,
                              stdin=subprocess.DEVNULL, capture_output=True, timeout=15, check=True)
    result = json.loads(measured.stdout)
    assert result['file_sha256'] == take['file_sha256'] and result['repeatability'] == 'opaque_execution', result
    path = cache_file(cli, stem, 'plugin-stems')
    assert path.exists() and stem['frames'] == take['frames'] + take['latency']
    selected = '--frames=12001:24703'
    replay, data = cli.export('opaque-replay', '--receipt', selected, hz=48000)
    assert replay['repeatability'] == 'captured_stem' and not replay['reviewable']
    assert set(replay['review_reasons']) == {'frame_range', 'opaque_processor'}
    assert decision(replay, 'lead')['pcm_sha256'] == stem['pcm_sha256']
    same(data, pcm[12001 * 8:24703 * 8], 'identical opaque capture')
    corrupt(path, 8)
    restored, _ = cli.export('opaque-damaged', '--receipt', selected, hz=48000)
    assert decision(restored, 'lead')['status'] == 'damaged'
    assert restored['repeatability'] == 'opaque_execution'
    assert decision(restored, 'lead')['stored'] and decision(restored, 'lead')['frames'] == stem['frames']
    fresh, _ = cli.export('opaque-fresh', '--receipt', '--fresh', hz=48000)
    assert decision(fresh, 'lead')['status'] == 'fresh' and fresh['repeatability'] == 'opaque_execution'
    cli.score(score.replace('0.5', '0.75'))
    different, _ = cli.export('opaque-new-settings', '--receipt', hz=48000)
    assert decision(different, 'lead')['key'] != stem['key'] and different['repeatability'] == 'opaque_execution'


def prefix(cli):
    score = '''piece boundary
meter 4/4
tempo 120bpm
form a:1 b:1 c:1
tail 0s
track lead = stack([note(C4, 5beats), note(E4).shift(9beats)]) -> synth.studio() -> master
bus master = [fx.limiter(ceiling_db = -6dB, lookahead_ms = 5ms)]
'''
    cli.score(score)
    whole, pcm = cli.export('initial', *LOW, '--receipt')
    assert whole['scope'] == 'full' and whole['cache']['stored']
    assert whole['input_coverage'] == 'complete' and not whole['fallback']
    assert whole['repeatability'] == 'native' and len(whole['realization_sha256']) == 64
    cli.score(score + '// this is not a new performance\n')
    comment, data = cli.export('comments', *LOW)
    assert comment['identity']['source_sha256'] != whole['identity']['source_sha256']
    assert comment['cache']['status'] == 'hit' and not comment['cache']['prefix_reused']
    assert comment['realization_sha256'] == whole['realization_sha256']
    same(data, pcm, 'comment')
    span = '--frames=1001:17123'
    initial, _ = cli.export('before-edit', *LOW, span)
    later = score.replace('note(E4)', 'note(G4)')
    cli.score(later)
    warm, data = cli.export('later', *LOW, span, '--receipt')
    assert warm['cache']['prefix_reused'] and warm['cache']['status'] == 'hit', warm
    assert warm['exactness']['Exact']['from_checkpoint'] == 1001
    assert warm['cache']['requested_prefix'] == initial['cache']['requested_prefix']
    assert warm['realization_sha256'] != whole['realization_sha256']
    same(data, pcm[8 * 1001:8 * 17123], 'late edits preserve a held-note prefix')
    _, after = cli.export('late-full', *LOW)
    assert after != pcm and after[:17123 * 8] == pcm[:17123 * 8]
    cli.score(later.replace('note(C4', 'note(D4'))
    changed, replayed = cli.export('earlier', *LOW, span)
    assert changed['cache']['status'] == 'miss' and not changed['cache']['prefix_reused']
    assert 'performance_changed' in changed['cache']['reasons']
    assert changed['cache']['requested_prefix'] != initial['cache']['requested_prefix']
    assert changed['exactness']['Exact']['from_checkpoint'] is None and replayed != data
    fresh, live = cli.export('reference', *LOW, span, '--fresh')
    assert fresh['cache']['status'] == 'fresh' and fresh['cache']['stored']
    same(live, replayed, 'earlier changes force exact prefix replay')
    # The manifest and its coverage are sealed, not just the PCM.
    corrupt(cache_file(cli, fresh['cache']), 17123 * 8 + 4)
    repaired, data = cli.export('events-repaired', *LOW, span)
    assert repaired['cache']['status'] == 'damaged' and repaired['cache']['stored']
    same(data, live, 'damaged event proof')
    # A cache write may fail *after* processing the prefix. The tiny saved
    # output is below the file-size ceiling; the checkpoint definitely isn't.
    def limit():
        signal.signal(signal.SIGXFSZ, signal.SIG_IGN)
        resource.setrlimit(resource.RLIMIT_FSIZE, (4096, 4096))
    p = subprocess.run([cli.exe, 'render', 'song.mz', *LOW, '--frames=16600:16800', '--fresh',
                        '-o', 'full-store.wav', '--json'], cwd=cli.root, env=cli.env, preexec_fn=limit,
                       capture_output=True, check=True, timeout=15)
    report = json.loads(p.stdout)
    assert report['cache']['issue'] and not report['cache']['stored']
    assert set(report['cache']['reasons']) == {'fresh', 'write_failed'}, report
    same((cli.root / 'full-store.wav').read_bytes()[56:], live[(16600 - 1001) * 8:(16800 - 1001) * 8], 'store full')


def native(cli):
    source = '''piece fingerprint
meter 1/4
tempo 120bpm
form a:1 b:1
tail 0.125s
track reed = note(C4, 2beats) -> sampler.zones([{path: "sample.wav", root: C4}], attack_ms = 0ms) -> master @ -6dB
bus master = [fx.limiter(lookahead_ms = 5ms, ceiling_db = -6dB)]
'''
    cli.score(source)
    sample = cli.root / 'sample.wav'
    cli.sample(sample.name, b'\x00\x20' * 9000)
    first, pcm = cli.export('captured', *LOW, '--receipt')
    stem = decision(first, 'reed')
    assert stem['kind'] == 'native_stem' and stem['stored'] and stem['status'] == 'miss', stem
    assert stem['frames'] == first['frames'] + first['latency'] and len(stem['pcm_sha256']) == 64
    path = cache_file(cli, stem, 'native-stems')
    assert path.is_file() and not path.stat().st_mode & 0o077
    original = (cli.root / 'captured.wav').read_bytes()
    again, data = cli.export('pruned', *LOW)
    assert decision(again, 'reed')['status'] == 'pruned'
    assert decision(again, 'reed')['reasons'] == ['checkpoint_hit']
    same(data, pcm, 'downstream hit prunes the sampler')
    cli.score(source.replace('-6dB\n', '-3dB\n'))
    path.parent.chmod(0o500)
    try:
        changed, data = cli.export('fader', *LOW)
    finally:
        path.parent.chmod(0o700)
    assert decision(changed, 'reed')['status'] == 'hit' and changed['cache']['status'] == 'miss'
    assert changed['latency'] == first['latency'] and data != pcm
    fresh, live = cli.export('forced', *LOW, '--fresh')
    assert decision(fresh, 'reed')['status'] == 'fresh' and decision(fresh, 'reed')['stored']
    same(data, live, 'live fader on pre-fader stem')
    cache_file(cli, fresh['cache']).unlink()
    corrupt(path, 1234)
    repaired, data = cli.export('stem-repaired', *LOW)
    assert decision(repaired, 'reed')['status'] == 'damaged' and decision(repaired, 'reed')['stored']
    same(data, live, 'recomputed a damaged native stem')
    # Reserve both writers, verifying read bypass does not become write failure
    # of the deliverable, and successful old entries remain intact.
    for directory in (path.parent, cache_file(cli, repaired['cache']).parent):
        fd = os.open(directory, os.O_RDONLY | os.O_DIRECTORY)
        slot = path if directory == path.parent else cache_file(cli, repaired['cache'])
        original_slot = slot.read_bytes()
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            busy, data = cli.export('busy-' + directory.name, *LOW, '--fresh')
        finally:
            os.close(fd)
        row = decision(busy, 'reed') if directory == path.parent else busy['cache']
        assert row['issue'] and not row['stored'], row
        assert 'writer_busy' in row['reasons'] and slot.read_bytes() == original_slot, row
        assert cli.stderr.count(b'cache: ') == 1 and b'serialize cache writers' in cli.stderr, cli.stderr
        assert not busy['warnings'], busy
        same(data, live, 'active writer')
    # A sparse old cache slot forces eviction without consuming a gigabyte.
    victim = path.with_name('0' * 64 + '.bmzpcm')
    with victim.open('wb') as f:
        f.truncate(1 << 30)
    victim.chmod(0o600)
    os.utime(victim, ns=(1, 1))
    cli.sample(sample.name, b'\x00\x08' * 9000)
    stale, data = cli.export('new-resource', *LOW)
    assert stale['cache']['status'] == 'miss' and decision(stale, 'reed')['key'] != stem['key']
    assert not victim.exists() and live != data
    sample.unlink()
    cli.run('render', *LOW, '-o', 'missing.wav', status=4)
    assert not (cli.root / 'missing.wav').exists()
    assert (cli.root / 'captured.wav').read_bytes() == original
    assert json.loads((cli.root / 'captured.wav.receipt.json').read_bytes()) == first


def stem_pressure(cli):
    header = '''piece allowance
meter 1/4
tempo 120bpm
form a:2
tail 0s
'''
    tracks = [f'track reed{i} = note(C4, 2beats) -> sampler.zones([{{path: "short.wav", root: C4}}]) -> master @ -24dB\n'
              for i in range(6)]
    cli.sample('short.wav', b'\x00\x08' * 8000)
    cli.score(header + ''.join(tracks))
    mib = 1 << 20
    pcm_size = 48000 * 8
    env = cli.env
    try:
        cli.env = dict(env, BMZ_STEM_MEMORY_MB='1', BMZ_STEM_STORE_MB='4')
        limited, _ = cli.export('limited', hz=48000)
        cache = limited['cache']
        assert cache['stem_memory_limit_bytes'] == mib and cache['stem_store_limit_bytes'] == 4 * mib
        assert cache['stem_memory_used_bytes'] == 2 * pcm_size
        saved = [s for s in cache['stems'] if s['stored']]
        skipped = [s for s in cache['stems'] if not s['stored']]
        assert len(saved) == 2 and len(skipped) == 4 and not limited['warnings'], limited
        for row in skipped:
            assert 'stem_memory_limit' in row['reasons'] and row['issue']
            assert row['budget'] == dict(kind='stem_memory_limit', required_bytes=pcm_size,
                                         available_bytes=mib - 2 * pcm_size, limit_bytes=mib), row
            assert not cache_file(cli, row, 'native-stems').exists()
        assert cli.stderr.count(b'cache: ') == 1 and b'4/6 stems' in cli.stderr
        assert b'BMZ_STEM_MEMORY_MB' in cli.stderr and b'warning:' not in cli.stderr, cli.stderr

        # One hit and one new capture share the same allowance after a note edit.
        lead = int(saved[0]['path'][-1])
        tracks[lead] = tracks[lead].replace('note(C4', 'note(D4')
        cli.score(header + ''.join(tracks))
        edited, mixed = cli.export('limited-edit', hz=48000)
        rows = edited['cache']['stems']
        assert sum(r['status'] == 'hit' for r in rows) == sum(r['stored'] for r in rows) == 1, rows
        assert edited['cache']['stem_memory_used_bytes'] == 2 * pcm_size
        cli.env['BMZ_STEM_MEMORY_MB'] = '4'
        enlarged, live = cli.export('enlarged', '--fresh', hz=48000)
        same(live, mixed, 'memory pressure during edit')
        assert enlarged['cache']['stem_memory_used_bytes'] == len(tracks) * pcm_size
        assert all(s['stored'] for s in enlarged['cache']['stems']) and b'cache: ' not in cli.stderr
        tracks[lead] = tracks[lead].replace('note(D4', 'note(E4')
        cli.score(header + ''.join(tracks))
        changed, reused = cli.export('enlarged-edit', hz=48000)
        assert sum(r['status'] == 'hit' for r in changed['cache']['stems']) == 5, changed
        _, uncached = cli.export('uncached-edit', '--profile', hz=48000)
        same(reused, uncached, 'replay unchanged tracks after a lead edit')

        # A larger directory allowance retains a sparse GiB slot; lowering
        # it evicts managed entries, not a neighbor outside the codec.
        store = cache_file(cli, saved[0], 'native-stems').parent
        victim = store / ('0' * 64 + '.bmzpcm')
        with victim.open('wb') as f:
            f.truncate(1 << 30)
        victim.chmod(0o600)
        os.utime(victim, ns=(1, 1))
        other = store / 'untouched.bmzpcm'
        other.write_bytes(b'unmanaged')
        cli.env['BMZ_STEM_STORE_MB'] = '2048'
        roomy, _ = cli.export('roomy-store', '--fresh', hz=48000)
        assert roomy['cache']['stem_store_limit_bytes'] == 2048 * mib and victim.exists()
        cli.env['BMZ_STEM_STORE_MB'] = '1'
        cli.score(header + tracks[lead])
        cli.export('reduced-store', '--fresh', hz=48000)
        assert not victim.exists() and other.read_bytes() == b'unmanaged'

        # Directory quota differs from both in-flight PCM and the fixed per-object ceiling.
        cli.score(header.replace('a:2', 'a:6') + tracks[lead])
        small, _ = cli.export('small-store', '--fresh', hz=48000)
        row, = small['cache']['stems']
        assert not row['stored'] and row['budget']['kind'] == 'stem_store_limit', row
        assert row['budget']['required_bytes'] > row['budget']['limit_bytes'] == mib
        assert small['cache']['stem_memory_used_bytes'] == 0
        for key, value in (('BMZ_STEM_MEMORY_MB', '0'), ('BMZ_STEM_MEMORY_MB', '4097'),
                           ('BMZ_STEM_STORE_MB', '1.5'), ('BMZ_STEM_STORE_MB', '16385')):
            cli.env = dict(env, **{key: value})
            cli.run('render', '-o', 'bad-budget.wav', status=2)
            assert not (cli.root / 'bad-budget.wav').exists()
    finally:
        cli.env = env


def apply_review(cli, change, sidecar, status):
    p = subprocess.run([cli.exe, 'apply', change, '--path', 'song.mz', '--as-reviewed', sidecar,
                        '--json'], env=cli.env, cwd=cli.root, timeout=15, capture_output=True)
    assert p.returncode == status, (p.returncode, p.stdout, p.stderr)


def reviewed_ramp(cli):
    def stage(source, name):
        cli.score(source.replace('-> master', '-> master @ -12dB'))
        change = cli.run('stage', '--node=air', '--param=gain_db', '--from=-12', '--to=-9',
                         '--local', '--summary=Balance')['change']
        take, pcm = cli.export(name, '--change', change, '--receipt', hz=48000)
        assert take['reviewable'] and take['change'] == change
        return take, pcm

    old, first = stage(RAMP, 'review-a')
    current, second = stage(LONG_RAMP, 'review-b')
    assert current['cache']['status'] == 'miss' and current['realization_sha256'] != old['realization_sha256']
    assert first != second
    source = cli.root / 'song.mz'
    before = source.read_bytes()
    apply_review(cli, current['change'], 'review-a.wav.receipt.json', 4)
    assert source.read_bytes() == before
    apply_review(cli, current['change'], 'review-b.wav.receipt.json', 0)
    assert source.read_bytes() != before
    _, published = cli.export('published-b', '--fresh', '--receipt', hz=48000)
    same(second, published, 'published clipped-ramp review')


def reviews(cli):
    cli.score('''piece proof
meter 1/4
tempo 120bpm
form a:1
tail 0s
track lead = note(C4) -> synth.studio() -> master @ -12dB
''')
    change = cli.run('stage', '--node=lead', '--param=gain_db', '--from=-12', '--to=-9',
                     '--local', '--summary=Balance')['change']
    proof, _ = cli.export('reviewed', '--change', change, '--receipt', hz=48000)
    assert proof['reviewable'] and not proof['review_reasons'] and not proof['profiled']
    sidecar = cli.root / 'reviewed.wav.receipt.json'
    def apply(status):
        apply_review(cli, change, sidecar, status)
    for field, bad in [('schema', 'bmz.render/999'), ('realization_sha256', None), ('profiled', True),
                       ('review_reasons', ['profile']), ('sections', []),
                       ('input_coverage', 'unverified'), ('pcm_sha256', '0' * 64)]:
        edited = dict(proof)
        if bad is None:
            del edited[field]
        else:
            edited[field] = bad
        sidecar.write_text(json.dumps(edited))
        apply(4)
    sidecar.write_text(json.dumps(proof))
    corrupt(cli.root / 'reviewed.wav', 99)
    apply(4)
    corrupt(cli.root / 'reviewed.wav', 99)
    apply(0)


if __name__ == '__main__':
    if len(sys.argv) != 2 or not __debug__:
        raise SystemExit('usage: python3 tools/check-evidence.py build/bmz (assertions required)')
    binary = Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix='bmz-evidence-') as directory:
        cli = Cli(Path(directory), binary)
        prefix(cli)
        scheduled_controls(cli)
        isolated_pad(cli)
        solo_end(cli)
        native(cli)
        stem_pressure(cli)
        reviews(cli)
        reviewed_ramp(cli)
        opaque(cli, binary.parent)
        assert not list(cli.root.rglob('*.pending')) and not list(cli.root.rglob('*.partial'))
        print('Evidence passed: sampled ramps, prefix coverage, solo tails, native and opaque stems, damage, pressure and review proofs')
