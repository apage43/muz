#!/usr/bin/env python3
"""Qualify durable feedback and listening invitations in fresh CLI processes."""

import hashlib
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


def tone(path, hz, rate, gain, frames=None, *, quiet_tail=False):
    with wave.open(str(path), 'wb') as w:
        w.setparams((1, 2, rate, 0, 'NONE', ''))
        def sample(i):
            amplitude = gain / 100 if quiet_tail and i >= rate // 2 else gain
            return round(amplitude * math.sin(2 * math.pi * hz * i / rate))
        w.writeframes(b''.join(struct.pack('<h', sample(i)) for i in range(frames or rate)))


def lufs(data):
    """Measure the actual stereo deliverable using the published 48 kHz biquads."""
    assert data[:4] == b'RIFF' and data[8:16] == b'WAVEfmt ' and data[48:52] == b'data'
    assert struct.unpack_from('<HHIIHH', data, 20) == (3, 2, 48000, 384000, 8, 32)
    pcm = memoryview(data)[56:].cast('f')
    assert len(pcm) % 2 == 0 and all(map(math.isfinite, pcm))
    hop = 4800
    energy = [0.0] * (len(pcm) // (2 * hop))
    for channel in (pcm[::2], pcm[1::2]):
        x1 = x2 = y1 = y2 = z1 = z2 = 0.0
        for n in range(len(energy)):
            total = 0.0
            for x in channel[n * hop:(n + 1) * hop]:
                y = (1.53512485958697 * x - 2.69169618940638 * x1 + 1.19839281085285 * x2
                     + 1.69065929318241 * y1 - 0.73248077421585 * y2)
                z = y - 2 * y1 + y2 + 1.99004745483398 * z1 - 0.99007225036621 * z2
                x1, x2, y1, y2, z1, z2 = x, x1, y, y1, z, z1
                total += z * z
            energy[n] += total
    # Whole 400 ms blocks, 75% overlap. Only survivors of the -70 LUFS
    # absolute gate contribute to the mean defining the relative gate.
    blocks = [sum(energy[i:i + 4]) / (4 * hop) for i in range(len(energy) - 3)]
    above = [p for p in blocks if p >= 10 ** ((-70 + 0.691) / 10)]
    assert above, 'no measurable integrated loudness'
    threshold = sum(above) / len(above) / 10
    gated = [p for p in above if p >= threshold]
    return -0.691 + 10 * math.log10(sum(gated) / len(gated))


def long_invitation(root):
    # Small mono sources but the matched stereo WAVs together exceed the
    # 64 MiB metadata journal. Both must be durable on the first success.
    (root / 'spine.mz').write_text('piece long_pair\nform a:1\ntrack t = note(C4, 1beats) -> synth.studio() -> master\n')
    for name, hz in [('left.wav', 440), ('right.wav', 660)]:
        path = root / name
        tone(path, hz, 8000, 8000)
        with wave.open(str(path)) as src:
            second = src.readframes(8000)
        with wave.open(str(path), 'wb') as dst:
            dst.setparams((1, 2, 8000, 0, 'NONE', ''))
            dst.writeframes(second * 90)
    request = ('request', '--blind', '--unverified', '--op-id', 'long-pair', '--prompt', 'Which line?',
               '--candidate', 'dry:Original:left.wav', '--candidate', 'other:Variant:right.wav')
    reply = run(root, *request)
    assert reply == run(root, *request) and len(reply['files']) == 2
    root = root.rename(root.with_name('moved'))
    moved = run(root, *request)
    assert moved['request'] == reply['request'] and moved['files'] == [str(root / '.bmz' / Path(p).name) for p in reply['files']]
    text = subprocess.check_output([BMZ, *request, '--no-daemon'], cwd=root, text=True, timeout=15)
    assert all(p in text for p in moved['files']) and not any(p in text for p in reply['files'])
    reply = moved
    key = json.loads((root / '.bmz' / f'listen-{reply["request"]}.json').read_text())
    hashes = []
    for path in reply['files']:
        file = root / path
        assert file.stat().st_size == 56 + 90 * 48000 * 8
        with file.open('rb') as f:
            hashes.append(hashlib.file_digest(f, 'sha256').hexdigest())
    assert hashes[0] != hashes[1] and hashes == key['record']['matched_sha256']
    # An idempotent retry must not silently endorse edited or missing audio.
    path = root / reply['files'][0]
    path.rename(root / 'spare.wav')
    run(root, *request, error=4)
    path.write_bytes(b'not a recording')
    run(root, *request, error=4)
    assert path.read_bytes() == b'not a recording'
    (root / 'spare.wav').replace(path)
    assert run(root, *request) == reply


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
    assert '--unverified' in run(root, *hidden, error=4)['error']['message']
    hidden = (*hidden, '--unverified')
    blind = run(root, *hidden)
    assert blind == run(root, *hidden)
    assert [c['id'] for c in blind['candidates']] == ['1', '2', '3']
    assert not any(c['recommended'] or c['audio_path'] for c in blind['candidates'])
    assert 'Private' not in str(blind) and 'private-room' not in str(blind)
    answer_blind = ('request', '--answer', blind['ulid'])
    for invalid in ('private-room', '0', '01', '4', 'X'):
        run(root, *answer_blind, '--pick', invalid, error=2)
    # A private numeric ID is not a public ordinal. Translate once, even
    # when replaying a receipt and even if the two number spaces overlap.
    numeric = (*answer_blind, '--pick', '1', '--op-id', 'blind-number')
    first_pick = run(root, *numeric)
    assert first_pick['chosen_candidate_id'] == '1' and run(root, *numeric) == first_pick
    record = root / '.bmz' / f'answer-{first_pick["ulid"]}.json'
    assert json.loads(record.read_text())['chosen_candidate_id'] == '3'

    tone(root / 'blue.wav', 400, 24000, 5000)
    # Unlike an RMS or ungated match, this must account for the shelf at
    # 6 kHz and exclude complete blocks of the 40 LU quieter ending.
    tone(root / 'wide.wav', 6000, 48000, 16000, quiet_tail=True)
    pair = ('request', '--blind', '--prompt', 'Pick one', '--candidate', 'private-dry:Dry original:blue.wav',
            '--candidate', 'private-wet:Wet trial:wide.wav')
    assert '--unverified' in run(root, *pair, error=4)['error']['message']
    tone(root / 'third.wav', 200, 48000, 8000)
    three = (*pair, '--candidate', 'private-room:Room:third.wav')
    assert '--unverified' in run(root, *three, error=4)['error']['message']
    multi = run(root, *three, '--unverified')
    assert multi['unverified'] and [c['id'] for c in multi['candidates']] == ['1', '2', '3']
    assert not list((root / '.bmz').glob('listen-*.wav'))  # match only the selected pair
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
    copies = [(root / path).read_bytes() for path in invite['files']]
    assert copies[0] != copies[1]
    for data in copies:
        pcm = memoryview(data)[56:].cast('f')
        assert len(pcm) == 96000 and pcm[::2] == pcm[1::2]
        assert math.isclose(lufs(data), invite['lufs'], abs_tol=0.0001)
    dry = next(i for i, c in enumerate(key['order']) if c['name'] == 'private-dry')
    with wave.open(str(root / 'blue.wav'), 'rb') as w:
        original_pcm = memoryview(w.readframes(w.getnframes())).cast('h')
    # Every source frame survives the 2x interpolation at unity gain.
    resampled = memoryview(copies[dry])[56:].cast('f')[::4]
    assert all(x == y / 32768 for x, y in zip(resampled, original_pcm, strict=True))
    tone(root / 'wide.wav', 800, 48000, 16000, 47900)
    assert 'durations' in run(root, *pair, '--unverified', error=4)['error']['message']
    tone(root / 'wide.wav', 800, 48000, 0)
    assert 'silent' in run(root, *pair, '--unverified', error=4)['error']['message']
    tone(root / 'blue.wav', 400, 24000, 5000, 9599)
    tone(root / 'wide.wav', 800, 48000, 16000, 19198)
    assert '400 ms' in run(root, *pair, '--unverified', error=4)['error']['message']
    rows = run(root, 'request')
    assert [r['ulid'] for r in rows['requests']] == [
        question['ulid'], choice['ulid'], blind['ulid'], multi['ulid'], invite['request']]
    assert rows['answers'] == [comment, vote, first_pick, second_pick] and source.read_bytes() == original
    assert [c['id'] for c in rows['requests'][-1]['candidates']] == ['1', '2']
    plain = subprocess.check_output([BMZ, 'request', '--no-daemon'], cwd=root, text=True, timeout=15)
    for private in ('private-room', 'private-dry', 'private-wet', 'Private third', 'Dry original', 'Wet trial', 'wide.wav'):
        assert private not in plain and private not in str(rows) and private not in str(invite)
    source.write_text('broken = (\n')
    assert run(root, 'note') == [note] and run(root, 'request') == rows
    assert run(root, *answered) == vote
    assert run(root, *pick) == second_pick


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='bmz-review-') as directory:
        qualify(Path(directory))
    with tempfile.TemporaryDirectory(prefix='bmz-review-') as directory:
        project = Path(directory) / 'original'
        project.mkdir()
        long_invitation(project)
    print('Review passed: notes, stable answers, blind receipt policy, gated LUFS and foreign listening copies')
