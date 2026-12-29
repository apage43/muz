#!/usr/bin/env python3
"""Qualify source-preserving parameter review in detached CLI processes."""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

os.environ.pop('BMZ_DAEMON', None)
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
    transport = [] if args[0] in ('eval', 'daemon') or '--daemon' in args else ['--no-daemon']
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
    # A neighbouring project appearing later does not own either song.
    (root / 'spine.mz').write_text(SCORE)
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


def project_scope(root):
    spine = root / 'spine.mz'
    lead = root / 'lead.mz'
    copy = root / 'copy.mz'
    source = ('piece ensemble\ntempo 180bpm\nform reply:1\ntail 0s\n'
              'let trim = -10dB\nbus air = [fx.gain(-3dB)] -> master\n')
    first = 'part melody = note(C4)\ntrack lead = melody -> synth.studio() -> air @ trim\n'
    second = 'part harmony = note(E4)\ntrack copy = harmony -> synth.studio() -> air @ trim\n'
    spine.write_text(source)
    lead.write_text(first)
    bus = ('air.gain', 'gain_db', -3, -2)
    ack = ('--local', '--acknowledge-bus', 'air')
    # A single contributor is not shared. A new file after listening must
    # invalidate both the printed candidate and the proposed scope.
    solo = stage(root, *bus, '--local', path=lead.name)
    assert solo['draft']['buses'] == [] and solo['draft']['controls'][0]['inputs'] == ['lead']
    own = solo['change']
    run(root, 'render', lead.name, '--change', own, '--receipt', '-o', 'solo.wav')
    copy.write_text(second)
    run(root, 'apply', own, '--path', lead.name, '--as-reviewed', 'solo.wav.receipt.json', error=4)
    run(root, 'render', spine.name, '--change', own, '-o', 'stale.wav', error=4)
    assert not (root / 'stale.wav').exists()
    failed = run(root, 'changes', 'rebase', lead.name, '--change', own)
    assert not failed['complete'] and 'shared-bus inputs' in failed['steps'][0]['reason']
    assert history(root, path=spine.name)[own]['stale']
    assert spine.read_text() == source

    narrow = run(root, 'eval', lead.name)
    assert narrow['isolated'] and [t['node'] for t in narrow['tracks']] == ['lead']
    base = run(root, 'eval', '.')["revision"]
    assert narrow['revision'] != base
    paths = (lead.name, spine.name, '.', copy.name)
    for path in paths:
        preview = stage(root, *bus, path=path)
        draft = preview['draft']
        assert preview['preview'] and draft['base'] == base
        assert draft['primary_file'] == draft['target_file'] == spine.name
        assert draft['buses'] == ['air']
        movement, = draft['controls']
        assert movement['inputs'] == ['copy', 'lead']
        refusal = stage(root, *bus, '--local', path=path, error=4)['error']['message']
        assert 'inputs: copy, lead' in refusal and '--acknowledge-bus air' in refusal
    stage(root, *bus, '--local', '--acknowledge-bus', 'other', path=lead.name, error=4)
    stage(root, *bus, *ack, '--expected-revision', narrow['revision'], path=lead.name, error=4)
    assert set(history(root)) == {own}
    # A track's own level remains local. A binding preview, in contrast,
    # must find its reader in the other member.
    level = ('lead', 'gain_db', -10, -8)
    linked = stage(root, *level, path=lead.name)
    assert set(linked['impact']) == {'copy', 'lead'}
    local = stage(root, *level, '--local', path=lead.name)
    assert local['impact'] == ['lead'] and local['draft']['target_file'] == lead.name
    staged = run(root, 'eval', spine.name, '--change', local['change'])
    assert {t['node']: t['gain_db'] for t in staged['tracks']} == {'lead': -8, 'copy': -10}
    run(root, 'changes', 'discard', local['change'], '--path', lead.name)

    approved = stage(root, *bus, *ack, '--expected-revision', base, path=lead.name)
    key = approved['change']
    for path in paths:
        assert stage(root, *bus, *ack, path=path)['change'] == key
        assert not history(root, path=path)[key]['stale']
        combined = run(root, 'changes', 'preview', path, '--change', key)
        assert combined['complete'] and combined['base'] == base
        assert combined['target'] == approved['draft']['target']
    proof = run(root, 'render', lead.name, '--change', key, '--receipt', '-o', 'both.wav')
    full = run(root, 'render', '.', '--change', key, '--receipt', '-o', 'full.wav')
    assert proof['base'] == base and proof['revision'] == approved['draft']['target']
    assert proof['pcm_blake3'] == full['pcm_blake3']
    apply = ('apply', key, '--path', spine.name, '--as-reviewed', 'both.wav.receipt.json')
    copy.unlink()
    run(root, *apply, error=4)
    assert not run(root, 'changes', 'rebase', spine.name, '--change', key)['complete']
    copy.write_text('part harmony { score { | e4:q\n')
    assert run(root, 'eval', lead.name)['isolated']
    assert history(root, path=lead.name)[key]['applicability'] == 'unknown'
    stage(root, *bus, *ack, path=lead.name, error=3)
    run(root, 'render', spine.name, '--change', key, '-o', 'broken.wav', error=3)
    run(root, *apply, error=3)
    assert spine.read_text() == source and lead.read_text() == first

    # A harmless sibling edit still needs an explicit rebase. The new
    # record and proof can be used through any alias of the same piece.
    copy.write_text('// shifted\n' + second)
    run(root, *apply, error=4)
    rebased = run(root, 'changes', 'rebase', lead.name, '--change', key)
    step, = rebased['steps']
    assert rebased['complete'] and step['status'] == 'rebased'
    current = step['by']
    assert not history(root, path=spine.name)[current]['stale']
    reviewed = run(root, 'render', spine.name, '--change', current, '--receipt', '-o', 'reviewed.wav')
    assert reviewed['base'] == run(root, 'eval', '.')['revision']
    reviewed_apply = ('apply', current, '--as-reviewed', 'reviewed.wav.receipt.json')
    published = run(root, *reviewed_apply, '--path', copy.name)
    assert published['reviewed'] == reviewed and run(root, *reviewed_apply, '--path', '.') == published
    assert spine.read_text() == source.replace('gain(-3dB)', 'gain(-2dB)')
    assert lead.read_text() == first and copy.read_text() == '// shifted\n' + second
    reopened = run(root, 'eval', '.')
    assert reopened['revision'] == reviewed['revision']
    assert {(t['node'], t['part'], t['output']) for t in reopened['tracks']} == {
        ('lead', 'melody', 'air'), ('copy', 'harmony', 'air')}


def imported_spine(root):
    spine = root / 'spine.mz'
    lead = root / 'lead.mz'
    copy = root / 'copy.mz'
    source = 'piece ensemble\nbus air = [fx.gain(-3dB)] -> master\n'
    first = ('use "spine.mz"\nform a:1\npart melody = note(C4)\n'
             'track lead = melody -> synth.studio() -> air\n')
    second = 'part harmony = note(E4)\ntrack copy = harmony -> synth.studio() -> air\n'
    spine.write_text(source)
    lead.write_text(first)
    copy.write_text(second)
    view = run(root, 'eval', lead.name)
    assert not view['isolated'] and [t['node'] for t in view['tracks']] == ['lead']
    base = run(root, 'eval', '.')['revision']
    bus = ('air.gain', 'gain_db', -3, -2)
    denied = stage(root, *bus, '--local', path=lead.name, error=4)['error']['message']
    assert 'inputs: copy, lead' in denied and '--acknowledge-bus air' in denied
    assert not history(root) and spine.read_text() == source
    staged = stage(root, *bus, '--local', '--acknowledge-bus', 'air', path=lead.name)
    draft = staged['draft']
    assert draft['base'] == base and draft['primary_file'] == draft['target_file'] == spine.name
    assert draft['buses'] == ['air'] and draft['controls'][0]['inputs'] == ['copy', 'lead']
    change = staged['change']
    proof = run(root, 'render', lead.name, '--change', change, '--receipt', '-o', 'mix.wav')
    assert proof['base'] == base and proof['revision'] == draft['target']
    assert proof['pcm_blake3'] == run(root, 'render', '.', '--change', change, '-o', 'full.wav')['pcm_blake3']
    apply = ('apply', change, '--path', lead.name, '--as-reviewed', 'mix.wav.receipt.json',
             '--op-id', 'imported-bus')
    copy.unlink()
    run(root, *apply, error=4)
    assert spine.read_text() == source
    copy.write_text(second)
    result = run(root, *apply)
    assert result['reviewed'] == proof and run(root, *apply) == result
    assert spine.read_text() == source.replace('-3dB', '-2dB')
    assert lead.read_text() == first and copy.read_text() == second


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


def broken_score(root):
    source = root / 'spine.mz'
    missing = SCORE.replace('let level = -10dB', 'let level = absent(-10dB)')
    source.write_text(missing)
    for flags in ((), ('--all',)):
        empty = run(root, 'changes', 'list', '.', *flags)
        assert empty['changes'] == [] and empty['revision'] == 0
        assert empty['tree_digest'] is None and empty['applicability'] == 'unknown'
        assert 'E0321' in empty['source_error']
    assert not (root / '.bmz').exists()
    run(root, 'changes', 'list', 'missing.mz', error=4)
    (root / 'empty').mkdir()
    run(root, 'changes', 'list', 'empty', error=3)
    (root / 'empty' / 'other.txt').write_text('part unfinished {\n')
    run(root, 'changes', 'list', 'empty/other.txt', error=3)

    source.write_text(SCORE)
    gain = ('lead', 'gain_db', -10)
    prior = stage(root, *gain, -8, '--local')['change']
    pending = stage(root, *gain, -7, '--local')['change']
    valid = run(root, 'changes', 'list', '.', '--all')
    current = next(r for r in valid['changes'] if r['id'] == pending)
    assert valid['applicability'] == 'known' and valid['tree_digest'] == current['base_tree_digest']
    active = run(root, 'changes', 'list', '.')
    assert active['tree_digest'] == valid['tree_digest'] and active['changes'] == [current]
    assert current['applicability'] == 'current' and current['stale'] is False

    source.write_text(missing)
    broken = run(root, 'changes', 'list', '.', '--all')
    rows = {r['id']: r for r in broken['changes']}
    assert broken['revision'] == valid['revision'] and broken['tree_digest'] is None
    assert rows[prior]['status'] == 'superseded' and rows[prior]['by'] == pending
    assert rows[pending]['draft'] == current['draft'] and rows[pending]['status'] == 'staged'
    assert rows[pending]['applicability'] == 'unknown' and rows[pending]['stale'] is None
    assert history(root, path=source.name) == {pending: rows[pending]}
    run(root, 'changes', 'preview', '.', '--change', pending, error=3)
    run(root, 'changes', 'rebase', '.', error=3)
    run(root, 'changes', 'discard', pending, error=3)
    assert 'daemon.absent' in run(root, 'changes', 'list', '.', '--daemon', error=4)['error']['message']
    run(root, 'daemon', 'restart')
    try:
        assert run(root, 'changes', 'list', '.', '--all', '--daemon') == broken
        assert 'daemon.active' in run(root, 'changes', 'discard', pending, error=4)['error']['message']
    finally:
        run(root, 'daemon', 'stop', '--force')
    assert source.read_text() == missing

    source.write_text('part unfinished { score { | c4:h\n')
    syntax = run(root, 'changes', 'list', '.')
    assert 'E0131' in syntax['source_error'] and syntax['changes'] == [rows[pending]]
    source.write_text('// shifted\n' + SCORE)
    stale = history(root)[pending]
    assert stale['applicability'] == 'stale' and stale['stale'] is True
    source.write_text(SCORE)
    assert run(root, 'changes', 'list', '.', '--all') == valid

    source.write_text(missing)
    revision = root / '.bmz' / 'journal' / 'revision'
    saved = revision.read_bytes()
    revision.write_bytes(b'broken')
    run(root, 'changes', 'list', '.', '--all', error=4)
    revision.write_bytes(saved)
    record = root / '.bmz' / f'change-{pending}.json'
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
    path.write_text('part unfinished {\n')
    run(root, 'apply', batch, *proof, error=3)
    assert path.read_text() == 'part unfinished {\n'
    path.write_text(SCORE)
    run(root, 'apply', ','.join(reversed(ids)), *proof, error=4)
    assert path.read_text() == SCORE
    published = run(root, 'apply', batch, *proof)
    assert published['reviewed'] == reviewed and run(root, 'apply', batch, *proof) == published
    expected = SCORE.replace('2kHz', '2.5kHz').replace('/* here */', '/* here */cents = 30c')
    expected = expected.replace('0.2st', '-0.15st').replace('pan = knobs.left', 'pan = -25%')
    assert path.read_text() == expected and not history(root)
    assert {s['status'] for s in history(root, '--all').values()} == {'applied'}


for qualify in (independent_gestures, project_scope, imported_spine, lifecycle, broken_score, devices):
    with tempfile.TemporaryDirectory(prefix='bmz-changes-') as directory:
        qualify(Path(directory))
print('Changes passed: native slots, units, linked review, bus inputs, history, conflicts and ordered receipt replay')
