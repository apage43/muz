#!/usr/bin/env python3
"""Qualify durable feedback and listening invitations in fresh CLI processes."""

import json
import math
from pathlib import Path
import shutil
import struct
import subprocess
import sys
import tempfile
import wave


BMZ = Path(sys.argv[1]).resolve()
EXAMPLE = Path(__file__).resolve().parents[1] / 'examples' / 'decision'


def run(root, *args, error=0):
    cmd = [BMZ, *args, '--json', '--no-daemon']
    p = subprocess.run(cmd, cwd=root, capture_output=True, text=True, timeout=15)
    if p.returncode != error:
        raise AssertionError((cmd, p.returncode, p.stdout, p.stderr))
    reply = json.loads(p.stdout)
    if error:
        assert reply['error']['code'] == error and reply['error']['message']
    return reply


def tone(path, hz, rate, gain, frames=None):
    with wave.open(str(path), 'wb') as w:
        w.setparams((1, 2, rate, 0, 'NONE', ''))
        w.writeframes(b''.join(struct.pack('<h', round(gain * math.sin(2 * math.pi * hz * i / rate)))
                               for i in range(frames or rate // 4)))


def rms(data):
    pcm = memoryview(data)[56:].cast('f')
    assert len(pcm) == 24000 and pcm[::2] == pcm[1::2]
    return math.sqrt(sum(x * x for x in pcm) / len(pcm))


def qualify(root):
    for src in EXAMPLE.glob('*.mz'):
        shutil.copyfile(src, root / src.name)
    source = root / 'spine.mz'
    original = source.read_bytes()
    assert run(root, 'note') == []
    assert run(root, 'request') == {'requests': [], 'answers': []}
    add = ('note', '.', '--add', 'Move the reply?', '--part', 'reed_line', '--section', 'refrain#2',
           '--target', 'spine.mz', '--span', '384000:408000', '--attach', 'old-take,edit-B', '--op-id', 'note-1')
    note = run(root, *add)
    assert note['span'] == {'start': 384000, 'end': 408000, 'unit': 'frames'}
    assert note['attached_changes'] == ['old-take', 'edit-B'] and note['target_file'] == 'spine.mz'
    assert note['section'] == 'refrain#2' and note['part_id'] == 'reed_line'
    assert run(root, *add) == note
    run(root, 'note', '--add', 'A different note', '--op-id', 'note-1', error=4)
    run(root, 'note', '--add', 'Not there', '--section', 'refrain#2', '--span', '0:48', error=2)
    assert run(root, 'note', 'spine.mz') == [note]

    question = run(root, 'request', '--prompt', 'What do you hear?')
    answer = ('request', '--answer', question['ulid'])
    run(root, *answer, '--pick', 'unknown', error=2)
    run(root, *answer, '--comment', '   ', error=2)
    comment = run(root, *answer, '--comment', 'A late entrance')
    assert comment['chosen_candidate_id'] is None and comment['comment'] == 'A late entrance'
    ask = ('request', '--prompt', 'Which color?', '--candidate', 'A:Blue', '--candidate', 'B:Wide:missing.wav')
    run(root, *ask, '--candidate', 'A:Again', error=2)
    run(root, *ask, '--candidate', 'C:Muted::rec', '--recommend', 'B', error=2)
    choice = run(root, *ask, '--candidate', 'C:Muted::recommended')
    assert [c['recommended'] for c in choice['candidates']] == [False, False, True]
    assert [c['audio_path'] for c in choice['candidates']] == [None, 'missing.wav', None]
    answered = ('request', '--answer', choice['ulid'], '--pick', 'C', '--comment', 'Keep the ending', '--op-id', 'pick-1')
    vote = run(root, *answered)
    assert run(root, *answered) == vote and vote['chosen_candidate_id'] == 'C'
    hidden = ('request', '--prompt', 'How is the balance?', '--blind', '--op-id', 'blind-options',
              '--candidate', '3:Private first', '--candidate', 'private-room:Private room:room.wav',
              '--candidate', '1:Private third::recommended')
    blind = run(root, *hidden)
    assert blind == run(root, *hidden)
    assert [c['id'] for c in blind['candidates']] == ['1', '2', '3']
    assert not any(c['recommended'] or c['audio_path'] for c in blind['candidates'])
    assert 'Private' not in str(blind) and 'private-room' not in str(blind)
    answer_blind = ('request', '--answer', blind['ulid'])
    for invalid in ('private-room', '0', '01', '4'):
        run(root, *answer_blind, '--pick', invalid, error=2)
    # A private numeric ID is not a public ordinal. Translate once, even
    # when replaying a receipt and even if the two number spaces overlap.
    numeric = (*answer_blind, '--pick', '1', '--op-id', 'blind-number')
    first_pick = run(root, *numeric)
    assert first_pick['chosen_candidate_id'] == '1' and run(root, *numeric) == first_pick
    record = root / '.bmz' / f'answer-{first_pick["ulid"]}.json'
    assert json.loads(record.read_text())['chosen_candidate_id'] == '3'

    tone(root / 'blue.wav', 400, 24000, 5000)
    tone(root / 'wide.wav', 800, 48000, 16000)
    pair = ('request', '--blind', '--prompt', 'Pick one', '--candidate', 'private-dry:Dry original:blue.wav',
            '--candidate', 'private-wet:Wet trial:wide.wav')
    run(root, *pair, error=4)  # no receipts; an equal duration proves nothing
    external = (*pair, '--unverified', '--op-id', 'foreign-1')
    invite = run(root, *external)
    assert not invite['aligned'] and invite == run(root, *external)
    assert 'Dry original' not in str(invite) and 'wide.wav' not in str(invite)
    pick = ('request', '--answer', invite['request'], '--pick', '2', '--op-id', 'foreign-vote')
    second_pick = run(root, *pick)
    assert second_pick['chosen_candidate_id'] == '2' and second_pick == run(root, *pick)
    key = json.loads((root / '.bmz' / f'listen-{invite["request"]}.json').read_text())
    record = root / '.bmz' / f'answer-{second_pick["ulid"]}.json'
    assert json.loads(record.read_text())['chosen_candidate_id'] == key['order'][1]['name']
    first, second = [(root / path).read_bytes() for path in invite['files']]
    assert first != second and math.isclose(rms(first), rms(second), rel_tol=1e-6)
    assert 0.10 < rms(first) < 0.11  # attenuate the louder clip, never boost the quieter
    tone(root / 'wide.wav', 800, 48000, 16000, 11900)
    run(root, *pair, '--unverified', error=4)
    tone(root / 'wide.wav', 800, 48000, 0)
    run(root, *pair, '--unverified', error=4)
    rows = run(root, 'request')
    assert [r['ulid'] for r in rows['requests']] == [question['ulid'], choice['ulid'], blind['ulid'], invite['request']]
    assert rows['answers'] == [comment, vote, first_pick, second_pick] and source.read_bytes() == original
    assert [c['id'] for c in rows['requests'][-1]['candidates']] == ['1', '2']
    plain = subprocess.check_output([BMZ, 'request', '--no-daemon'], cwd=root, text=True, timeout=15)
    for private in ('private-room', 'private-dry', 'private-wet', 'Private third', 'Dry original', 'Wet trial', 'wide.wav'):
        assert private not in plain and private not in str(rows) and private not in str(invite)
    source.write_text('broken = (\n')
    assert run(root, 'note') == [note] and run(root, 'request') == rows
    assert run(root, *answered) == vote
    assert run(root, *pick) == second_pick


with tempfile.TemporaryDirectory(prefix='bmz-review-') as directory:
    qualify(Path(directory))
print('Review passed: notes, open questions, recommendations, stable answers, replay and foreign listening copies')
