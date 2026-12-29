"""Exercise the public CLI in a new process per decision, without a sound device."""

import json
import os
from math import isclose
from pathlib import Path
import runpy
import shutil
import subprocess
import sys
import tempfile


BMZ = Path(sys.argv[1]).resolve()
EXAMPLE = Path(__file__).resolve().parents[1] / 'examples' / 'decision'
LOOP = 'refrain#2'
lufs = runpy.run_path(str(Path(__file__).with_name('check-review.py')))['lufs']


def run(root, *args, error=0, tuning=None):
    command = [BMZ, *args, '--json']
    env = dict(os.environ)
    if tuning is None:
        env.pop('BMZ_PATCH_TUNING', None)
    else:
        env['BMZ_PATCH_TUNING'] = tuning
    p = subprocess.run(command, cwd=root, capture_output=True, text=True, timeout=15, env=env)
    if p.returncode != error:
        raise AssertionError((command, p.returncode, p.stdout, p.stderr))
    reply = json.loads(p.stdout)
    if error:
        assert reply['error']['code'] == error and reply['error']['message']
    return reply


def event_evidence(root):
    src = root / 'timing.mz'
    score = '''piece timing
meter 4/4
tempo 120bpm
form a:1
part melody in a : Poly = note(C4, 4beats, gate = 0.5)
track keys = melody -> synth.studio() -> master
'''
    src.write_text(score)

    def events(*args):
        report = run(root, 'eval', src.name, '--events', '--block-size', '127', *args)
        assert not report['unsupported']
        return report

    def trace(node, error=0):
        return run(root, 'trace', src.name, '--section', 'a#1', '--node', node, error=error)

    note = trace('keys')
    assert note['start'] == 0 and note['end'] == note['written_end_frame'] == 96_000
    assert note['release_s'] == 1 and note['release_frame'] == 48_000
    assert 'keys' in trace('melody', error=3)['error']['message']
    whole = events()
    assert whole['unbounded'] is True and whole['has_events'] is True
    assert (whole['start_frame'], whole['end_frame']) == (0, 48_001)
    rows, = whole['nodes'].values()
    assert [(at, offset, next(iter(tag))) for at, offset, tag in rows] == [
        (0, 0, 'NoteOn'), (48_000, 48_000 % 127, 'NoteOff')]
    assert rows[-1][2]['NoteOff']['tone_id'] == note['tone_id']
    bounded = events('--frames', '0:96000')
    assert bounded['unbounded'] is False and bounded['end_frame'] == 96_000
    assert bounded['nodes'] == whole['nodes']
    before, = events('--frames', '0:48000')['nodes'].values()
    assert before == rows[:1]
    sought, = events('--frames', '47999:48001')['nodes'].values()
    assert sought == [[47_999, 0, rows[0][2]], [48_000, 1, rows[1][2]]]
    quiet = events('--frames', '48001:96000')
    assert quiet['unbounded'] is False and quiet['has_events'] is False and not quiet['nodes']
    assert (quiet['start_frame'], quiet['end_frame']) == (48_001, 96_000)

    src.write_text(score + '''track layer = melody -> synth.studio() -> master
automate keys.instrument.gain_db = curve([[0beats, -9dB], [3beats, -6dB]], "smooth_step")
''')
    hint = trace('melody', error=3)['error']['message']
    assert 'keys' in hint and 'layer' in hint
    # A final smooth step has a 4 ms ramp but no separate endpoint row.
    motion = events('--sample-rate', '44100')
    assert motion['end_frame'] == 66_150 + 176 + 1

    # Both times round to frame zero; dispatch still holds for one frame.
    src.write_text(score.replace('4beats, gate = 0.5', '0.001beats, gate = 0.015'))
    brief = trace('keys')
    assert brief['release_s'] * 48_000 < 0.5
    short, = events()['nodes'].values()
    assert short[-1][0] == brief['release_frame'] == 1

    src.write_text(score.replace('note(C4, 4beats, gate = 0.5)', 'rest(4beats)'))
    silent = events()
    assert silent['unbounded'] is True and silent['has_events'] is False
    assert silent['end_frame'] == 0 and not silent['nodes']


def bends(root):
    score = root / 'pitch.study.mz'
    score.write_text('''meter 1/4
tempo 120bpm
form a:1
tail 0s
patch voice() : Instrument {
 out stereo(osc.sine(note.freq * exp2(note.tuning / 12)) * note.gate * 0.25)
}
part lead = note(A4, 1beats, gate = 1).express({ tuning: [[0, 0], [1, 2]] })
track solo = lead -> voice() -> master
''')
    assert run(root, 'eval', score.name)['piece'] == 'pitch.study'
    assert run(root, 'eval', '.')['piece'] == root.stem
    assert 'BMZ_PATCH_TUNING' in run(root, 'eval', score.name, tuning='approx', error=2)['error']['message']
    events = ('eval', score.name, '--events', '--block-size', '127')
    smooth = run(root, *events)
    assert smooth == run(root, *events, tuning='smooth')
    legacy = run(root, *events, tuning='stepped')
    for report in (smooth, legacy):
        rows, = report['nodes'].values()
        assert report['end_frame'] == 24_001
        off, = [row for row in rows if 'NoteOff' in row[2]]
        assert off[:2] == [24_000, 24_000 % 127]
        assert off[2]['NoteOff']['tone_id'] == rows[0][2]['NoteOn']['tone_id']
        ramps = [(at, ev) for at, _, ev in rows if 'VoiceExpressionRamp' in ev]
        steps = [at for at, _, ev in rows if 'VoiceExpression' in ev]
        if report is smooth:
            assert len(ramps) == 1 and ramps[0][0] == 0 and steps == [0] and rows[-1] == off, rows
        else:
            # The Rust scheduler sends the final expression after the off on
            # their shared frame; neither event may fall off the half-open span.
            assert not ramps and len(steps) == 35 and steps[0] == 0 and steps[-1] == 24_000, rows
            assert rows[-2] == off and rows[-1][2]['VoiceExpression']['value'] == 2, rows[-2:]
    for i, mode in enumerate((None, 'stepped', 'smooth', 'stepped')):
        proof = run(root, 'render', score.name, '--section', 'a#1', '-o', f'{i}.wav', tuning=mode)
        assert proof['identity']['patch_tuning'] == (mode or 'smooth')
        assert proof['start'] == 0 and proof['frames'] == 24000
        if i >= 2:
            assert (root / f'{i}.wav').read_bytes() == (root / f'{i-2}.wav').read_bytes()
    assert (root / '0.wav').read_bytes() != (root / '1.wav').read_bytes()
    print('Tuning passed: file and directory titles, default ramps, opt-in steps, note-off and cached replays')


def partial_review(root):
    # Changing a fader on the second player is inaudible in the first pass.
    src = root / 'spine.mz'
    src.write_text('''piece scope
meter 1/4
tempo 120bpm
form early:1 late:1
tail 0s
part line in late = note(A4, 1beats)
track lead = line -> synth.studio() -> master @ -12dB
''')
    original = src.read_bytes()
    change = run(root, 'stage', '.', '--node', 'lead', '--param', 'gain_db', '--from=-12',
                 '--to=-9', '--local', '--summary', 'Balance')['change']
    render = ('render', '.', '--section', 'early#1')
    a = run(root, *render, '-o', 'saved.wav')
    b = run(root, *render, '--change', change, '--receipt', '-o', 'trial.wav')
    assert a['pcm_blake3'] == b['pcm_blake3']
    apply = ('apply', change, '--as-reviewed', 'trial.wav.receipt.json')
    refusal = run(root, *apply, error=4)
    assert '--acknowledge-whole-piece' in refusal['error']['message'] and src.read_bytes() == original
    sidecar = root / 'trial.wav.receipt.json'
    sidecar.write_text(json.dumps(b | {'cache_claims': 'verified'}))
    run(root, *apply, '--acknowledge-whole-piece', error=4)
    assert src.read_bytes() == original
    # A full recording needs no waiver. It must still match the selected
    # policy even on this synth-only score with identical PCM under both.
    full = run(root, 'render', '.', '--change', change, '--receipt', '-o', 'full.wav')
    apply = ('apply', change, '--as-reviewed', 'full.wav.receipt.json', '--op-id', 'review-scope')
    assert 'tuning' in run(root, *apply, tuning='stepped', error=4)['error']['message'].lower()
    assert src.read_bytes() == original
    published = run(root, *apply)
    assert not published['whole_piece_acknowledged'] and published['reviewed'] == full
    assert published == run(root, *apply)
    run(root, *apply, tuning='stepped', error=4)
    assert src.read_bytes() == original.replace(b'-12dB', b'-9dB')
    print('Scope passed: silent passage, full review, unverified cache claims and policy-bound retries')


def stage(root, *scope, error=0):
    return run(root, 'stage', '.', '--node', 'reed', '--param', 'gain_db', '--from=-12',
               '--to=-9', *scope, '--summary', 'Bring out the reply', error=error)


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

    preview = stage(root)
    assert preview['preview'] and preview['impact'] == ['reed', 'flute']
    refusal = stage(root, '--linked', error=4)
    assert preview['review'] in refusal['error']['message']
    assert not run(root, 'changes', 'list', '.')['changes'] and source.read_bytes() == original
    local = stage(root, '--local')
    linked = stage(root, '--linked', '--review-id', preview['review'])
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

    request = ('request', '.', '--blind', '--prompt', 'Which balance?',
               '--candidate', 'A:Original:saved.wav', '--candidate', 'B:Adjusted:trial.wav')
    # Individual receipts fit the reader, but both delivery diagnostics
    # together cannot fit in one sealed listening record.
    before = {p: p.read_bytes() for p in (root / 'saved.wav.receipt.json', root / 'trial.wav.receipt.json')}
    for path, data in before.items():
        receipt = json.loads(data)
        receipt['cache']['issue'] = 'd' * (2 * 1024 * 1024)
        path.write_text(json.dumps(receipt))
    assert 'review record limit' in run(root, *request, error=4)['error']['message']
    assert not list((root / '.bmz').glob('listen-*')) and not run(root, 'request')['requests']
    for path, data in before.items():
        path.write_bytes(data)
    invite = run(root, *request)
    assert invite['aligned'] and invite['section'] == LOOP
    copies = [(root / path).read_bytes() for path in invite['files']]
    assert copies[0] != copies[1] and all(len(data) == 56 + 384000 * 8 for data in copies)
    saved = (root / 'saved.wav').read_bytes()
    quiet = min((saved, reviewed), key=lufs)
    assert quiet in copies  # no makeup gain, and the source file is untouched
    assert all(isclose(lufs(data), invite['lufs'], abs_tol=0.0001) for data in copies)
    assert 'Original' not in str(invite) and 'Adjusted' not in str(invite)
    run(root, 'render', '.', '--section', 'refrain#1', '--receipt', '-o', 'earlier.wav')
    run(root, *request, '--candidate', 'C:Other occurrence:earlier.wav', error=4)
    multi = run(root, *request, '--candidate', 'C:Linked:linked.wav')
    assert not multi['unverified'] and multi['section'] == LOOP
    assert [c['id'] for c in multi['candidates']] == ['1', '2', '3']
    assert 'Linked' not in str(multi) and 'linked.wav' not in str(multi)
    assert source.read_bytes() == original and patch.read_bytes() == effect

    apply = ('apply', change, '--as-reviewed', 'trial.wav.receipt.json')
    refused = run(root, *apply, error=4)
    assert '--acknowledge-whole-piece' in refused['error']['message'] and LOOP in refused['error']['message']
    assert source.read_bytes() == original
    apply += ('--acknowledge-whole-piece',)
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
    pending = run(root, 'changes', 'list', '.')
    assert 'fresh preview' in stage(root, '--linked', preview['review'], error=4)['error']['message']
    assert run(root, 'changes', 'list', '.') == pending
    run(root, 'apply', linked['change'], '--as-reviewed', 'linked.wav.receipt.json', '--acknowledge-whole-piece', error=4)
    run(root, 'eval', '.', '--change', linked['change'], error=4)
    assert source.read_bytes() == third and not list((root / '.bmz').glob('applied-*'))
    source.write_bytes(original)

    published = run(root, *apply)
    assert published['reviewed'] == b and b['cache_claims'] == 'unverified'
    assert published['whole_piece_acknowledged']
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


for case in (bends, partial_review):
    with tempfile.TemporaryDirectory(prefix='bmz-proof-') as directory:
        case(Path(directory))

with tempfile.TemporaryDirectory(prefix='bmz-events-') as directory:
    event_evidence(Path(directory))


with tempfile.TemporaryDirectory(prefix='bmz-decision-') as directory:
    decision(Path(directory))
