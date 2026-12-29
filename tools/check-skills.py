#!/usr/bin/env python3
"""Run the published composer recipes with isolated state and a detached BMZ."""

from hashlib import sha256
import json
import math
import os
from pathlib import Path
import re
import runpy
import shutil
import struct
import subprocess
import sys
import tempfile
import zlib

ROOT = Path(__file__).resolve().parents[1]
Cli = runpy.run_path(str(ROOT / 'tools/check-writing.py'))['Cli']


def block(cli, name, index, **variables):
    text = (cli.root / 'skills' / f'bmz-{name}' / 'SKILL.md').read_text(encoding='utf-8')
    script = re.findall(r'^```sh\n(.*?)^```$', text, re.M | re.S)[index]
    env = dict(cli.env, PATH=str(cli.root) + os.pathsep + os.defpath, **variables)
    run = subprocess.run(['sh', '-ec', script], env=env, cwd=cli.root, capture_output=True, timeout=45)
    if run.returncode:
        raise AssertionError((name, index, run.returncode, run.stderr.decode(errors='replace')[:500]))
    if name == 'visualizer':
        return
    rows = []
    decoder = json.JSONDecoder()
    data = run.stdout.decode().strip()
    while data:
        row, end = decoder.raw_decode(data)
        rows.append(row)
        data = data[end:].lstrip()
    return rows


def workflow(cli):
    for source in (ROOT / 'examples/decision').glob('*.mz'):
        shutil.copyfile(source, cli.root / source.name)
    spine = cli.root / 'spine.mz'
    with spine.open('a', encoding='utf-8') as file:
        file.write('\ncheck reed: stem_null(< -100dB, scope = "refrain#2")\n')
    original = spine.read_bytes()
    notes, _, trace = block(cli, 'note', 0)
    assert notes == [] and trace['start'] == 384000
    proposal, = block(cli, 'note', 1)
    assert proposal['impact'] == ['reed']
    change = proposal['change']
    preview, note, _ = block(cli, 'note', 2, CHANGE=change)
    assert preview['complete'] and preview['steps'][0]['id'] == change
    assert note['span'] == {'start': trace['start'], 'end': trace['end'], 'unit': 'frames'}
    assert note['attached_changes'] == [change] and note['part_id'] == 'reed_line'
    assert cli.data('note', '.', '--json') == [note] and spine.read_bytes() == original

    _, saved, trial, stems = block(cli, 'ab', 0, CHANGE=change)
    assert json.loads((cli.root / 'before.json').read_bytes())['metrics'] == saved
    assert {item['id'] for item in stems['files']} == {'reed', 'air'}
    for name in ('telemetry.lufs', 'telemetry.true_peak_dbtp', 'telemetry.ltas_2k_4k_db'):
        before, = [r for r in saved if r['gate_id'] == name]
        after, = [r for r in trial if r['gate_id'] == name]
        assert before['analysis']['start_frame'] == trace['start']
        assert math.isclose(after['value'] - before['value'], after['baseline_delta'], abs_tol=1e-6)
    assert any(r['gate_id'] == 'stem_null' and r['status'] == 'Unverified' for r in saved)
    neutral, = block(cli, 'ab', 1)
    assert any(r['gate_id'] == 'stem_null' and r['status'] == 'Passed' for r in neutral)
    failed = cli.data('check', '.', '--section', 'refrain#2', '--change', change,
                      '--reference', 'reed=before-stems/reed.wav', '--json', status=1)
    assert any(r['gate_id'] == 'stem_null' and r['status'] == 'Failed' for r in failed)

    a, b, invite = block(cli, 'request', 0, CHANGE=change)
    assert invite['aligned'] and invite['section'] == 'refrain#2'
    assert a['pcm_sha256'] != b['pcm_sha256'] and b['revision'] == preview['target']
    assert all((cli.root / path).is_file() for path in invite['files'])
    assert 'audition/' not in str(invite) and spine.read_bytes() == original
    box, = block(cli, 'request', 1)
    assert not box['answers'] and [r['ulid'] for r in box['requests']] == [invite['request']]
    # Simulate the two response types only in this synthetic, private workspace.
    req = invite['request']
    answer = cli.data('request', '.', '--answer', req, '--comment', 'Fixture only', '--json')
    assert answer['chosen_candidate_id'] is None
    public = json.loads((cli.root / '.bmz' / f'listen-{req}.json').read_bytes())['order']
    pick = str(1 + [row['name'] for row in public].index('B'))
    cli.data('request', '.', '--answer', req, '--pick', pick, '--json')
    reopened, = block(cli, 'request', 1)
    assert any(row['request_ulid'] == req and row['chosen_candidate_id'] == pick for row in reopened['answers'])
    applied, history, checks = block(cli, 'request', 2, CHANGE=change)
    assert applied['reviewed'] == b and all(r['status'] != 'Failed' for r in checks)
    assert cli.evaluate('.')['revision'] == b['revision']
    assert spine.read_bytes() == original.replace(b'@ winds', b'@ -9dB', 1)

    # Feedback moves the project counter even when there are no pending edits.
    add = ('note', '.', '--add', 'Fixture only', '--expected-revision', str(history['revision']), '--json')
    error = cli.data(*add, '--target', 'reed', status=2)['error']['message']
    assert '--target' in error and spine.name in error, error
    response = cli.data(*add)
    assert response['target_file'] == spine.name
    listing = cli.run('changes', 'list', '.').stdout.decode()
    assert 'changes: (none)' in listing and f"Project revision: {response['sequence']}" in listing, listing


VISUAL = '''piece anonymous_probe
meter 2/4, refrain#2: 3/8
tempo ramp(210bpm -> 143bpm)
form refrain:1 refrain:1
tail 0.037s
harmony refrain = | Dm7 |
part timekeeper in refrain : Poly {
  score { | d4:e r:e f4:e | }
  with displace(13ms), gate(65%)
}
part other in refrain = note(G4, 0.5beats).shift(0.75beats)
track bells = timekeeper -> synth.studio() -> air @ -12dB
track echo = other -> synth.studio() -> master @ -18dB
bus air = [fx.gain(-3dB)] -> master
automate air.gain_db: -6dB -> 0dB smooth
'''


def pixels(path):
    data = path.read_bytes()
    assert data[:8] == b'\x89PNG\r\n\x1a\n'
    compressed = bytearray()
    offset = 8
    while offset < len(data):
        size, tag = struct.unpack_from('>I4s', data, offset)
        assert tag in (b'IHDR', b'IDAT', b'IEND')  # no identifying text or metadata
        if tag == b'IDAT':
            compressed.extend(data[offset + 8:offset + 8 + size])
        offset += size + 12
    raw = zlib.decompress(compressed)
    assert len(raw) == 360 * (640 * 3 + 1) and len(set(raw)) > 12
    return raw


def visualize(cli):
    piece = cli.write('probe.mz', VISUAL)
    original = cli.evaluate(piece)
    vis = cli.root / 'skills/bmz-visualizer'
    block(cli, 'visualizer', 0, PIECE=str(piece), VIS=str(vis))
    root = cli.root / 'proof'
    meta = json.loads((root / 'timing.json').read_bytes())
    assert 'anonymous_probe' not in str(meta) and 'bells' not in str(meta)
    receipt = cli.data('stems', piece, '--buses', '--format', 'wav', '--section', 'refrain#2',
                       '-o', 'verification', '--json')
    master, = [item for item in receipt['files'] if item['id'] == 'master']
    assert sha256((root / 'mix.wav').read_bytes()).hexdigest() == master['file_sha256']
    assert receipt['tail_frames'] > 0 and (meta['start'], meta['end']) == (receipt['start'], receipt['end'])
    rate = receipt['sample_rate']
    section = original['timeline']['sections'][1]
    assert meta['sections'][1][0] == round(section['start_s'] * rate)
    assert meta['beats'][-1][2:] == [3, 8] and meta['harmony'][-1][1:] == [2, 4]
    assert meta['accents'][-1] == round(original['timeline']['automations'][0]['waypoints'][-1]['time_s'] * rate)
    note = original['performed']['timekeeper']['tones'][2]
    assert meta['notes'][0][:3] == [round(note['onset_s'] * rate), round(note['release_s'] * rate), 62]
    assert meta['notes'][0][0] > meta['start']  # performed displacement, not the section boundary
    images = sorted(root.glob('*.png'))
    rows = [json.loads(line) for line in (root / 'levels.jsonl').read_text().splitlines()]
    assert len(images) == len(rows) == math.ceil(receipt['frames'] * 30 / rate)
    assert rows[0][0] == receipt['start'] and rows[-1][1] == receipt['end']
    assert all(left[1] == right[0] for left, right in zip(rows, rows[1:]))
    assert meta['taps'] == 3 and any(len(set(row[2:])) == 3 for row in rows)
    assert pixels(images[0]) != pixels(images[len(images) // 2]) != pixels(images[-1])
    # Change only gain, leaving all events intact. The geometry must respond to the taps.
    piece.write_text(VISUAL.replace('-12dB', '-60dB'), encoding='utf-8')
    root.rename(cli.root / 'before')
    block(cli, 'visualizer', 0, PIECE=str(piece), VIS=str(vis))
    assert json.loads((root / 'timing.json').read_bytes()) == meta
    assert (root / '000001.png').read_bytes() != (cli.root / 'before/000001.png').read_bytes()


if __name__ == '__main__':
    for task in (workflow, visualize):
        with tempfile.TemporaryDirectory() as folder:
            cli = Cli(Path(sys.argv[1]).resolve(), Path(folder))
            shutil.copytree(ROOT / 'skills', cli.root / 'skills')
            task(cli)
    print('Composer skills: anchored review, baseline deltas, null, blind decisions and performed stem animation passed')
