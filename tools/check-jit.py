#!/usr/bin/env python3
"""Exercise native patch reuse across independent, offline bmz renders."""
from concurrent.futures import ThreadPoolExecutor
from math import isfinite
import os
from pathlib import Path
import re
import stat
import struct
import subprocess
import sys
import tempfile


# Each instrument owns one channel, so a silent or stale sibling cannot hide
# behind the other one. Both depend on the rate but use different native calls.
SCORE = '''piece jit_probe
meter 1/4
tempo 120bpm
tail 0s
form probe:1
patch chime(amount: Ratio = 25%) : Instrument {
  node wave = osc.sine(note.freq * exp2(note.expr(3) / 12.0))
  out stereo(tanh(wave) * amount, 0)
}
patch air() : Instrument {
  node hiss = noise.white()
  node body = filter.one_pole_lp(hiss, 1400Hz)
  out stereo(0, body * 0.25)
}
track melody = note(A4, 1beats).express({ tuning: 7 }) -> chime(amount = 18%) -> master
track breath = note(C4, 1beats) -> air() -> master
'''


def pcm(path, rate):
    data = path.read_bytes()
    assert data[:4] == b'RIFF' and data[8:12] == b'WAVE', path
    chunks = {}
    pos = 12
    while pos + 8 <= len(data):
        name, size = struct.unpack_from('<4sI', data, pos)
        pos += 8
        chunks[name] = memoryview(data)[pos:pos + size]
        pos += size + (size & 1)
    assert struct.unpack_from('<HHIIHH', chunks[b'fmt ']) == (3, 2, rate, rate * 8, 8, 32), path
    audio = chunks[b'data']
    assert len(audio) == 4096 * 8, path
    samples = audio.cast('f')
    assert all(map(isfinite, samples)), path
    for channel in (0, 1):
        assert max(map(abs, samples[channel::2])) > 0.001, (path, 'silent channel', channel)
    return audio


class Probe:
    def __init__(self, exe, root):
        self.exe, self.root = exe, root
        root.mkdir(mode=0o700)
        self.env = {'LC_ALL': 'C.UTF-8', 'PATH': os.defpath}
        for key in ('HOME', 'TMPDIR', 'XDG_CACHE_HOME', 'XDG_STATE_HOME', 'XDG_CONFIG_HOME',
                    'XDG_DATA_HOME', 'XDG_RUNTIME_DIR'):
            directory = root / key
            directory.mkdir(mode=0o700)
            self.env[key] = str(directory)
        self.store = root / 'XDG_CACHE_HOME/bmz/jit'
        self.state = root / 'XDG_STATE_HOME/bmz'

    def render(self, name, *, score=SCORE, rate=48000, mode='trace', interpreted=False, compiled=0):
        # Separate projects and output files even for simultaneous writers.
        cwd = self.root / name
        cwd.mkdir(mode=0o700)
        (cwd / 'probe.mz').write_text(score, encoding='utf-8')
        args = [self.exe, 'render', 'probe.mz', '--no-daemon', '--fresh', '--frames=0:4096',
                f'--sample-rate={rate}', '-o', 'mix.wav']
        if interpreted:
            args.append('--interpreted')
        env = self.env if mode is None else self.env | {'BMZ_JIT_CACHE': mode}
        run = subprocess.run(args, cwd=cwd, env=env, input=b'', capture_output=True, timeout=15)
        assert run.returncode == 0, (name, run.returncode, run.stderr[:1500], run.stdout[:500])
        events = [line for line in run.stderr.splitlines() if line.startswith(b'bmz-jit:')]
        if interpreted or mode != 'trace':
            assert not events, (name, events)
        else:
            misses = events.count(b'bmz-jit: compiled')
            hits = events.count(b'bmz-jit: hit')
            assert len(events) == hits + misses == 2, (name, run.stderr[:1500])
            # In a race either writer can finish first, independently per object.
            assert compiled is None or misses == compiled, (name, events)
        return pcm(cwd / 'mix.wav', rate)

    def objects(self):
        for directory in (self.state, self.store):
            info = directory.lstat()
            assert stat.S_ISDIR(info.st_mode) and info.st_uid == os.geteuid(), directory
            assert not info.st_mode & 0o077, directory
        entries = sorted(self.store.glob('*.o'))
        assert len(entries) == 2, entries
        for entry in entries:
            info = entry.lstat()
            assert re.fullmatch(r'[0-9a-f]{64}\.o', entry.name), entry
            assert stat.S_ISREG(info.st_mode) and info.st_uid == os.geteuid(), entry
            assert not info.st_mode & 0o077, entry
        return entries


def edits(probe, original):
    for name, score, channel, misses in (
        ('literal', SCORE.replace('1400Hz', '6200Hz'), 1, 1),
        ('knob', SCORE.replace('18%', '44%'), 0, 0),
    ):
        reference = probe.render(name + '-vm', score=score, interpreted=True)
        before, after = original.cast('f'), reference.cast('f')
        assert max(abs(a - b) for a, b in zip(before[channel::2], after[channel::2])) > 0.01, name
        sibling = 1 - channel
        assert before[sibling::2] == after[sibling::2], (name, 'sibling changed')
        assert probe.render(name, score=score, compiled=misses) == reference, name
        assert probe.render(name + '-warm', score=score) == reference, name
        assert probe.render(name + '-revert') == original, name

    reference = probe.render('rate-vm', rate=44100, interpreted=True)
    assert reference != original
    assert probe.render('rate', rate=44100, compiled=2) == reference
    assert probe.render('rate-warm', rate=44100) == reference


def damaged(probe, original, a, b):
    first, second = a.read_bytes(), b.read_bytes()
    a.write_bytes(first[:len(first) // 2])
    assert probe.render('truncated', compiled=1) == original
    broken = bytearray(second)
    broken[len(broken) // 2] ^= 1
    b.write_bytes(broken)
    assert probe.render('corrupt', compiled=1) == original
    assert probe.render('repaired') == original
    # The expression-read mask is part of the authenticated state, too.
    altered = bytearray(first)
    altered[0] ^= 8
    a.write_bytes(altered)
    assert probe.render('metadata', compiled=1) == original

    # Both files are intact and authenticated, but under the wrong identities.
    a.write_bytes(second)
    b.write_bytes(first)
    assert probe.render('swapped', compiled=2) == original
    assert probe.render('swap-repaired') == original

    a.chmod(0o666)
    assert probe.render('unsafe-file', compiled=1) == original
    a.chmod(0o600)
    target = probe.root / 'outside'
    a.rename(target)
    saved = target.read_bytes()
    stamp = target.stat().st_mtime_ns
    a.symlink_to(target)
    assert probe.render('symlink', compiled=1) == original
    assert target.read_bytes() == saved and target.stat().st_mtime_ns == stamp
    if a.is_symlink():
        a.unlink()
        target.rename(a)

    for name, directory in [('unsafe-cache', probe.store), ('unsafe-state', probe.state)]:
        directory.chmod(0o777)
        try:
            assert probe.render(name, compiled=2) == original
        finally:
            directory.chmod(0o700)
    assert probe.render('safe-again') == original
    private = probe.store.with_name('relocated')
    probe.store.rename(private)
    probe.store.symlink_to(private, target_is_directory=True)
    assert probe.render('directory-symlink', compiled=2) == original
    probe.store.unlink()
    private.rename(probe.store)

    a.unlink()
    b.unlink()
    probe.store.chmod(0o500)
    try:
        if not os.access(probe.store, os.W_OK):
            assert probe.render('read-only', compiled=2) == original
            assert not a.exists() and not b.exists()
    finally:
        probe.store.chmod(0o700)


def check(exe, root):
    probe = Probe(exe, root / 'serial')
    original = probe.render('interpreter', interpreted=True)
    assert probe.render('disabled', mode='0') == original
    assert not probe.store.exists() and not probe.state.exists(), 'unexpected JIT writes'
    assert probe.render('cold', compiled=2) == original
    a, b = probe.objects()
    assert probe.render('warm') == original
    edits(probe, original)
    damaged(probe, original, a, b)

    # No trace setting is needed to populate the store. Relative XDG paths
    # must resolve via the private HOME, not the render's working directory.
    fallback = Probe(exe, root / 'default')
    fallback.env.update(XDG_CACHE_HOME='relative-cache', XDG_STATE_HOME='relative-state')
    assert fallback.render('default', mode=None) == original
    assert (fallback.root / 'HOME/.cache/bmz/jit').is_dir()
    assert (fallback.root / 'HOME/.local/state/bmz').is_dir()
    assert fallback.render('default-warm') == original

    # Simulate a full cache without allocating 64 MiB of audio or objects.
    full = Probe(exe, root / 'bounded')
    full.store.mkdir(mode=0o700, parents=True)
    full.store.parent.chmod(0o700)
    old = full.store / ('0' * 64 + '.o')
    old.touch(mode=0o600)
    with old.open('wb') as partial:
        partial.truncate(64 * 1024 * 1024)
    assert full.render('replace', compiled=2) == original
    assert not old.exists()
    assert full.render('bounded-warm') == original

    race = Probe(exe, root / 'race')
    with ThreadPoolExecutor(max_workers=4) as pool:
        writers = [pool.submit(race.render, f'writer-{i}', compiled=None) for i in range(4)]
        for writer in writers:
            assert writer.result() == original
    race.objects()
    assert race.render('reader') == original

    # A separate owner secret must not authenticate otherwise valid objects.
    race.env['XDG_STATE_HOME'] = probe.env['XDG_STATE_HOME']
    assert race.render('different-key', compiled=2) == original


if __name__ == '__main__':
    if not __debug__ or len(sys.argv) != 2:
        raise SystemExit('usage: python3 tools/check-jit.py build/bmz (assertions required)')
    with tempfile.TemporaryDirectory(prefix='bmz-jit-', dir='/tmp') as directory:
        check(Path(sys.argv[1]).resolve(strict=True), Path(directory))
    print('JIT: cross-process hits, exact PCM, edits, rate, disabled, damaged and unsafe stores, concurrent writers passed')