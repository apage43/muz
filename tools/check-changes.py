#!/usr/bin/env python3
"""Qualify source-preserving parameter review in detached CLI processes."""

import json
from pathlib import Path
import subprocess
import sys
import tempfile

BMZ = Path(sys.argv[1]).resolve()
SCORE = '''piece changes
meter 4/4
tempo 180bpm
form reply:1
tail 0s
let level = -10dB
let other = -10dB
let knobs = { tone: 2kHz, left: -10% }
part line in reply { score { | c4:q r:h r:q | } }
bus air = [fx.gain(gain_db = -3dB)] -> master
track lead = line -> synth.studio(cutoff = knobs.tone) -> [fx.pitch_shift(/* here */).id("tune")] -> air @ level pan = knobs.left
track copy = line -> synth.studio() -> [fx.pitch_shift(cents = 5c).with(cents = 0.2st).id("detune")] -> air @ level - 1dB
'''


def run(root, *args, error=0):
    transport = [] if args[0] == 'eval' else ['--no-daemon']
    cmd = [BMZ, *args, *transport, '--json']
    proc = subprocess.run(cmd, cwd=root, text=True, capture_output=True, timeout=20)
    assert proc.returncode == error, (cmd, proc.returncode, proc.stdout, proc.stderr)
    result = json.loads(proc.stdout)
    if error:
        assert result['error']['code'] == error and result['error']['message']
    return result


def stage(root, node, param, before, after, *options, error=0, path='.'):
    return run(root, 'stage', path, '--node', node, '--param', param, f'--from={before}',
               f'--to={after}', '--summary', f'Adjust {node}.{param}', *options, error=error)


def history(root, *options, path='.'):
    result = run(root, 'changes', 'list', path, *options)
    return {r['id']: r for r in result['changes']}


def independent_gestures(root):
    # Both files use the same journal and exactly the same music and identifiers.
    a, b = 'first.mz', 'second.mz'
    for name in (a, b):
        (root / name).write_text(SCORE)
    gain = ('lead', 'gain_db', -10)
    first = stage(root, *gain, -8, '--local', path=a)['change']
    second = stage(root, *gain, -7, '--local', path=b)['change']
    assert history(root, path=a)[first]['primary_file'] == a
    assert history(root, path=b)[second]['primary_file'] == b
    assert stage(root, *gain, -10, '--local', path=b)['withdrawn']
    assert history(root, path=a)[first]['status'] == 'staged'
    stage(root, *gain, -10, '--local', path=b, error=4)
    assert history(root, '--all', path=b)[second]['status'] == 'discarded'

    # Replacing a reference by a different binding of equal value invalidates
    # the first proposal. A new gesture must not resolve that conflict for us.
    (root / a).write_text(SCORE.replace('@ level pan', '@ other pan'))
    conflict = run(root, 'changes', 'rebase', a, '--change', first)
    assert not conflict['complete'] and conflict['steps'][0]['status'] == 'conflict'
    fresh = stage(root, *gain, -6, '--local', path=a)['change']
    rows = history(root, path=a)
    assert rows[first]['stale'] and not rows[fresh]['stale']
    assert stage(root, *gain, -10, '--local', path=a)['withdrawn']
    rows = history(root, '--all', path=a)
    assert rows[first]['status'] == 'staged' and rows[fresh]['status'] == 'discarded'

    # A harmless external shift also needs an explicit rebase, even though
    # both gestures resolve to exactly the same control, expression and file.
    bus = ('air.gain', 'gain_db', -3)
    options = ('--local', '--acknowledge-bus', 'air')
    older = stage(root, *bus, -2, *options, path=a)['change']
    (root / a).write_text('// external edit\\n' + (root / a).read_text())
    newer = stage(root, *bus, -1, *options, path=a)['change']
    rows = history(root, path=a)
    assert rows[older]['stale'] and not rows[newer]['stale']
    assert stage(root, *bus, -3, *options, path=a)['withdrawn']
    assert history(root, path=a)[older]['status'] == 'staged'


def lifecycle(root):
    source = root / 'spine.mz'
    original = SCORE.replace('\n', '\r\n').encode()
    source.write_bytes(original)
    gain = ('lead', 'gain_db', -10, -8)
    trial = stage(root, *gain)
    assert trial['preview'] and not trial['change'] and not history(root)
    moved = {m['node']: (m['from_value'], m['to_value']) for m in trial['draft']['controls']}
    assert moved == {'lead': (-10, -8), 'copy': (-11, -9)}
    stage(root, *gain, '--linked', error=4)
    stage(root, 'lead', 'gain_db', -10, -7, '--linked', trial['review'], error=4)
    linked = stage(root, *gain, '--linked', trial['review'])['change']
    stage(root, 'copy', 'gain_db', -11, -9, '--local', error=4)
    stage(root, 'lead', 'gain_db', -9, -8, '--local', error=4)
    stage(root, *gain, '--local', '--target', 'elsewhere.mz', error=4)
    stage(root, 'air.gain', 'gain_db', -3, -2, '--local', error=4)
    bus = stage(root, 'air.gain', 'gain_db', -3, -2, '--local', '--acknowledge-bus', 'air')['change']
    replay = (*gain, '--local', '--target', 'spine.mz', '--op-id', 'detached-move')
    first = stage(root, *replay)['change']
    second = stage(root, 'lead', 'gain_db', -10, -7, '--local')['change']
    assert stage(root, *replay)['change'] == first
    stage(root, 'lead', 'gain_db', -10, -7, '--local', '--op-id', 'detached-move', error=4)
    assert history(root, '--all')[first]['by'] == second
    run(root, 'eval', '.', '--change', first, error=4)
    gone = stage(root, 'lead', 'gain_db', -10, -10, '--local')
    assert gone['withdrawn'] and second not in history(root)
    assert history(root, '--all')[second]['status'] == 'discarded'
    again = stage(root, *gain, '--local')['change']
    assert again != first
    overlap = ','.join((again, linked))
    refusal = run(root, 'changes', 'preview', '.', '--changes', overlap)
    assert not refusal['complete'] and not refusal['target']
    assert [s['status'] for s in refusal['steps']] == ['resolved', 'conflict']
    run(root, 'eval', '.', '--changes', overlap, error=4)
    run(root, 'changes', 'discard', again, '--path', '.')
    assert source.read_bytes() == original

    source.write_bytes(b'// line shifted\r\n' + original)
    assert all(row['stale'] for row in history(root).values())
    shifted = run(root, 'changes', 'rebase', '.')
    mapping = {s['id']: s['by'] for s in shifted['steps']}
    assert shifted['complete'] and set(mapping) == {linked, bus}
    assert all(history(root, '--all')[old]['status'] == 'superseded' for old in mapping)
    untouched = stage(root, 'lead', 'pan', -0.1, 0.1, '--local')['change']
    source.write_bytes(original.replace(b'@ level pan', b'@ other pan') +
                       b'track third = line -> synth.studio() -> air\r\n')
    conflicts = run(root, 'changes', 'rebase', '.')
    results = {s['id']: s for s in conflicts['steps']}
    assert not conflicts['complete'] and results[untouched]['status'] == 'rebased'
    assert all(results[key]['status'] == 'conflict' and results[key]['reason'] for key in mapping.values())
    assert set(history(root)) == {*mapping.values(), results[untouched]['by']}
    record = root / '.bmz' / f'change-{mapping[linked]}.json'
    record.write_bytes(record.read_bytes() + b' ')
    run(root, 'changes', 'list', '.', error=4)


def devices(root):
    path = root / 'spine.mz'
    path.write_text(SCORE)
    control = ('lead.instrument', 'cutoff_hz', 2000, 2500)
    stage(root, *control, '--param-idx', '0', '--linked', error=4)
    tone = stage(root, *control, '--param-idx', '1', '--linked')
    assert 'tone: 2.5kHz' in tone['diff']
    insert = stage(root, 'lead.tune', 'cents', 0, 30, '--param-idx', '1', '--local')
    assert '/* here */cents = 30c).id("tune")' in insert['diff']
    explicit = stage(root, 'copy.detune', 'cents', 20, -15, '--local')
    assert '5c).with(cents = -0.15st)' in explicit['diff']
    pan = stage(root, 'lead', 'pan', -0.1, -0.25, '--local')
    assert 'pan = -25%' in pan['diff']
    ids = [c['change'] for c in (tone, insert, explicit, pan)]
    batch = ','.join(ids)
    preview = run(root, 'changes', 'preview', '.', '--changes', batch)
    assert preview['complete'] and [s['id'] for s in preview['steps']] == ids
    assert path.read_text() == SCORE
    run(root, 'changes', 'preview', '.', '--changes', f'{ids[0]},{ids[0]}', error=4)
    reviewed = run(root, 'render', '.', '--changes', batch, '--receipt', '-o', 'trial.wav')
    assert reviewed['change'] == batch and reviewed['revision'] == preview['target']
    proof = ('--as-reviewed', 'trial.wav.receipt.json')
    run(root, 'apply', ','.join(reversed(ids)), *proof, error=4)
    assert path.read_text() == SCORE
    published = run(root, 'apply', batch, *proof)
    assert published['reviewed'] == reviewed and run(root, 'apply', batch, *proof) == published
    expected = SCORE.replace('2kHz', '2.5kHz').replace('/* here */', '/* here */cents = 30c')
    expected = expected.replace('0.2st', '-0.15st').replace('pan = knobs.left', 'pan = -25%')
    assert path.read_text() == expected and not history(root)
    assert {s['status'] for s in history(root, '--all').values()} == {'applied'}


for qualify in (independent_gestures, lifecycle, devices):
    with tempfile.TemporaryDirectory(prefix='bmz-changes-') as directory:
        qualify(Path(directory))
print('Changes passed: native slots, units, linked review, bus inputs, history, conflicts and ordered receipt replay')
