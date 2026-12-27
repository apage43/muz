"""Exercise the public CLI in a new process per decision, without a sound device."""

import json
from math import isclose, sqrt
from pathlib import Path
import shutil
import struct
import subprocess
import sys
import tempfile


BMZ = Path(sys.argv[1]).resolve()
EXAMPLE = Path(__file__).resolve().parents[1] / 'examples' / 'decision'
LOOP = 'refrain#2'


def run(root, *args, error=0):
    command = [BMZ, *args, '--json']
    p = subprocess.run(command, cwd=root, capture_output=True, text=True, timeout=15)
    if p.returncode != error:
        raise AssertionError((command, p.returncode, p.stdout, p.stderr))
    reply = json.loads(p.stdout)
    if error:
        assert reply['error']['code'] == error and reply['error']['message']
    return reply


def stage(root, scope):
    return run(root, 'stage', '.', '--node', 'reed', '--param', 'gain_db', '--from=-12',
               '--to=-9', scope, '--summary', 'Bring out the reply')


def rms(path):
    # Inspect the actual anonymized deliverable, not its claimed loudness.
    data = path.read_bytes()
    assert data[:4] == b'RIFF' and data[8:16] == b'WAVEfmt ' and data[48:52] == b'data'
    assert struct.unpack_from('<HHIIHH', data, 20) == (3, 2, 48000, 384000, 8, 32)
    assert len(data) == 56 + 384000 * 8
    pcm = memoryview(data)[56:].cast('f')
    return sqrt(sum(x * x for x in pcm) / len(pcm))


def decision(root):
    for src in EXAMPLE.glob('*.mz'):
        shutil.copyfile(src, root / src.name)
    source = root / 'spine.mz'
    patch = root / 'tape_warmth.mz'
    original, effect = source.read_bytes(), patch.read_bytes()
    first = run(root, 'trace', '.', '--node', 'reed', '--section', 'refrain#1')
    second = run(root, 'trace', '.', '--node', 'reed', '--section', LOOP)
    assert second['start'] - first['start'] == 384000 and second['end'] == 408000
    assert second['line'] == first['line'] and second['key'] == 62
    assert original[second['byte_start']:second['byte_end']] == second['written'].encode() == b'd4:q'
    assert not (root / '.bmz').exists()

    local, linked = stage(root, '--local'), stage(root, '--linked')
    assert local['impact'] == ['reed'] and linked['impact'] == ['reed', 'flute']
    change = local['change']
    assert stage(root, '--local')['change'] == change
    assert [t['gain_db'] for t in run(root, 'eval', '.')['tracks']] == [-12, -12]
    assert [t['gain_db'] for t in run(root, 'eval', '.', '--change', change)['tracks']] == [-9, -12]
    assert [t['gain_db'] for t in run(root, 'eval', '.', '--change', linked['change'])['tracks']] == [-9, -9]
    run(root, 'eval', '.', '--change', 'missing', error=4)
    run(root, 'check', '.', '--audio', '--change', change)
    render = ('render', '.', '--section', LOOP, '--receipt')
    a = run(root, *render, '-o', 'saved.wav')
    b = run(root, *render, '--change', change, '-o', 'trial.wav')
    run(root, *render, '--change', linked['change'], '-o', 'linked.wav')
    run(root, 'render', '.', '--change', change, '-o', 'whole.wav')
    trial = root / 'trial.wav'
    reviewed = trial.read_bytes()
    assert a['revision'] == b['base'] and a['pcm_blake3'] != b['pcm_blake3']
    assert reviewed[56:] == (root / 'whole.wav').read_bytes()[56 + 384000 * 8:]
    run(root, *render, '-o', 'trial.wav', error=4)
    assert trial.read_bytes() == reviewed

    invite = run(root, 'request', '.', '--blind', '--prompt', 'Which balance?',
                 '--candidate', 'A:Original:saved.wav', '--candidate', 'B:Adjusted:trial.wav')
    left, right = (root / path for path in invite['files'])
    assert left.read_bytes() != right.read_bytes()
    assert isclose(rms(left), rms(right), rel_tol=1e-7)
    assert 'Original' not in str(invite) and 'Adjusted' not in str(invite)
    assert source.read_bytes() == original and patch.read_bytes() == effect

    apply = ('apply', change, '--as-reviewed', 'trial.wav.receipt.json')
    run(root, 'apply', change, '--as-reviewed', 'saved.wav.receipt.json', error=4)
    trial.write_bytes(reviewed[:-1])
    run(root, *apply, error=4)
    trial.write_bytes(reviewed)
    patch.write_bytes(effect.replace(b'22%', b'26%'))
    run(root, *apply, error=4)
    assert source.read_bytes() == original and b'26%' in patch.read_bytes()
    patch.write_bytes(effect)
    third = original + b'\ntrack oboe = reed_line -> synth.studio() -> air @ winds\n'
    source.write_bytes(third)
    assert run(root, 'eval', '.')['tracks'][0]['linked'] == ['reed', 'flute', 'oboe']
    run(root, 'apply', linked['change'], '--as-reviewed', 'linked.wav.receipt.json', error=4)
    run(root, 'eval', '.', '--change', linked['change'], error=4)
    assert source.read_bytes() == third and not list((root / '.bmz').glob('applied-*'))
    source.write_bytes(original)

    published = run(root, *apply)
    assert published['reviewed'] == b
    assert source.read_bytes() == original.replace(b'@ winds', b'@ -9dB', 1)
    assert patch.read_bytes() == effect
    inode = source.stat().st_ino
    revision = root / '.bmz' / 'journal' / 'revision'
    generation = revision.read_bytes()
    assert run(root, *apply) == published
    assert source.stat().st_ino == inode and revision.read_bytes() == generation
    assert run(root, 'eval', '.')['revision'] == b['revision']
    run(root, *render, '-o', 'reopened.wav')
    assert (root / 'reopened.wav').read_bytes() == reviewed
    print('Decision passed: exact second occurrence, A/B, stale inputs, apply, retry and byte-identical reopen')


with tempfile.TemporaryDirectory(prefix='bmz-decision-') as directory:
    decision(Path(directory))
