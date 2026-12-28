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
        p = subprocess.run([cli.exe, 'apply', change, '--path', 'song.mz', '--as-reviewed', sidecar,
                            '--json'], env=cli.env, cwd=cli.root, timeout=15, capture_output=True)
        assert p.returncode == status, (p.returncode, p.stdout, p.stderr)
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
        native(cli)
        stem_pressure(cli)
        reviews(cli)
        opaque(cli, binary.parent)
        assert not list(cli.root.rglob('*.pending')) and not list(cli.root.rglob('*.partial'))
        print('Evidence passed: prefix coverage, native and opaque stems, damage, pressure and review proofs')
