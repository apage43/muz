#!/usr/bin/env python3
"""Exercise both installed profiles on migrated copies, outside the source tree."""

import argparse
from hashlib import sha256
import json
from pathlib import Path
import runpy
import shutil
import stat
import subprocess as sp
import sys
import tempfile
import xml.etree.ElementTree as ET
from zipfile import ZipFile


TOOLS = Path(__file__).resolve().parent
dist = runpy.run_path(str(TOOLS / 'check-dist.py'))
interchange = runpy.run_path(str(TOOLS / 'check-interchange.py'))
SCORE = '''piece voyage
meter 4/4
tempo 120bpm
form a:1
tail 0s
part melody in a : Poly { score { | d4:q r:h. | } }
track reed = melody -> synth.studio() -> master @ -12dB
'''


def run(cwd, env, *args):
    result = sp.run(args, cwd=cwd, env=env, input=b'', capture_output=True, timeout=30)
    assert result.returncode == 0, (args, result.returncode, result.stdout[:600], result.stderr[:600])
    return result.stdout


def render(root, cli, name, *scope):
    report = cli('render', '.', *scope, '--receipt', '-o', name)
    assert not report['preview'] and json.loads((root / (name + '.receipt.json')).read_bytes()) == report
    item, = report['files']
    raw = (root / item['path']).read_bytes()
    assert (root / item['path']).samefile(root / name) and sha256(raw).hexdigest() == item['file_sha256']
    pcm = interchange['record']['wav'](raw, report['frames'], 48000, 32)
    assert sha256(pcm).hexdigest() == item['pcm_sha256'] and interchange['record']['peak'](pcm) > 0
    return report, pcm


def headless(root, cli, prior):
    scope = ('--section', 'refrain#2')
    change = cli('stage', '.', '--node', 'reed', '--param', 'gain_db', '--from=-12', '--to=-9',
                 '--local', '--summary', 'Bring out the reply')['change']
    saved, a = render(root, cli, 'saved.wav', *scope)
    trial, b = render(root, cli, 'trial.wav', *scope, '--change', change)
    assert saved['revision'] == trial['base'] and a != b
    invite = cli('request', '.', '--blind', '--prompt', 'Which balance?', '--candidate', 'A:Original:saved.wav',
                 '--candidate', 'B:Adjusted:trial.wav')
    assert invite['aligned'] and invite['section'] == 'refrain#2'
    copies = [(root / path).read_bytes() for path in invite['files']]
    assert len(copies) == 2 and copies[0] != copies[1] and all(len(x) == len(b) + 56 for x in copies)
    key = json.loads((root / '.bmz' / f"listen-{invite['request']}.json").read_bytes())
    assert key['record']['matched_sha256'] == [sha256(data).hexdigest() for data in copies]
    assert {c['name']: c['receipt'] for c in key['order']} == {'A': saved, 'B': trial}
    # This fixture publishes a predetermined candidate. No vote is invented.
    published = cli('apply', change, '--as-reviewed', 'trial.wav.receipt.json', '--acknowledge-whole-piece')
    assert published['reviewed'] == trial and published['whole_piece_acknowledged']
    reopened = cli('eval', '.')
    assert reopened['revision'] == trial['revision'] and [t['gain_db'] for t in reopened['tracks']] == [-9, -12]
    requests = cli('request', '.')
    assert requests['requests'][:-1] == prior['requests'] and requests['answers'] == prior['answers']
    assert requests['requests'][-1]['ulid'] == invite['request']
    assert [(root / path).read_bytes() for path in invite['files']] == copies
    assert render(root, cli, 'published.wav', *scope)[1] == b
    _, whole = render(root, cli, 'whole.wav')
    assert whole[trial['start'] * 8:trial['end'] * 8] == b


def handoff(root, cli, pcm, tone):
    assert cli('dawproject', '.', '-o', 'mix.dawproject', '--stems')['exported']
    with ZipFile(root / 'mix.dawproject') as archive:
        assert archive.testzip() is None
        project = ET.fromstring(archive.read('project.xml'))
        tracks = {t.get('name'): t.get('id') for t in project.findall('Structure/Track')}
        lanes = {t.get('track'): t for t in project.findall('.//Lanes[@track]')}
        note, = lanes[tracks['reed']].iter('Note')
        assert (float(note.get('time')), int(note.get('key'))) == (0, 63)
        # The handoff uses performed gate length, not the written quarter.
        beats = (tone['release_s'] - tone['onset_s']) * 2
        assert abs(float(note.get('duration')) - beats) <= 1 / interchange['PPQ']
        audio, = lanes[tracks['reed.stem']].iter('Audio')
        raw = archive.read(audio.find('File').get('path'))
        assert interchange['record']['wav'](raw, 96000, 48000, 32) == pcm
    assert cli('dawproject', '.', '-o', 'mix.mid')['exported']
    events = interchange['midi_tracks'](root / 'mix.mid')['reed']
    assert [(e[0], e[2]) for e in events if e[1] >> 4 == 9 and e[3]] == [(0, 63)]
    releases = [(e[0], e[2]) for e in events if e[1] >> 4 == 8 or (e[1] >> 4 == 9 and not e[3])]
    assert releases == [(round(beats * interchange['SMF']), 63)]


def full(root, cli, env, exe):
    argv = sys.argv
    try:
        sys.argv = [argv[0], str(exe)]
        windows = runpy.run_path(str(TOOLS / 'check-windows.py'))
    finally:
        sys.argv = argv
    until = windows['until']
    score = root / 'spine.mz'
    assert cli('eval', '.')['performed']['melody']['tones'][0]['pitch_midi'] == 62
    with tempfile.TemporaryDirectory(prefix='bmz-display-') as tmp, windows['display'](Path(tmp)) as display:
        private = {**env, 'DISPLAY': display['DISPLAY']}

        def window():
            return sp.run(['xdotool', 'search', '--onlyvisible', '--name', '^BMZ Desk$'], cwd=root,
                          env=private, capture_output=True, timeout=4).stdout.strip().decode()

        for reopen in (False, True):
            with sp.Popen([windows['DESK'], '.', '--silent', '--no-daemon', '--size', '1080x700'],
                          env=private, cwd=root) as desk:
                try:
                    win = until(window, 'installed Desk did not open')
                    run(root, private, 'xdotool', 'windowfocus', '--sync', win)
                    windows['wait_painted'](private, win)
                    run(root, private, 'xdotool', 'key', '2')
                    if reopen:
                        run(root, private, 'xdotool', 'key', 'space')
                        until(lambda: windows['players'](desk.pid), 'saved project could not play after relaunch')
                    else:
                        run(root, private, 'xdotool', 'key', '--delay', '145', '5', 'Tab', 'Up', 'ctrl+Return')
                        record = until(lambda: next((root / '.bmz').glob('change-*.json'), None), 'Sketch did not stage')
                        change = record.stem.removeprefix('change-')
                        assert score.read_text() == SCORE
                        staged = cli('eval', '.', '--change', change)
                        assert staged['performed']['melody']['tones'][0]['pitch_midi'] == 63
                        # A real close on a dirty project must protect the draft.
                        # Return defaults to Keep editing, never Discard.
                        windows['close_window'](private, win)
                        run(root, private, 'xdotool', 'key', '--delay', '150', 'ctrl+s', 'Return')
                        assert desk.poll() is None and score.read_text() == SCORE
                        run(root, private, 'xdotool', 'key', 'ctrl+s')
                        until(lambda: score.read_text() != SCORE, 'Desk did not publish the reviewed rewrite')
                    windows['close_window'](private, win)
                    assert desk.wait(timeout=8) == 0
                finally:
                    if desk.poll() is None:
                        desk.terminate()
                    desk.wait(timeout=5)
            if not reopen:
                receipt, pcm = render(root, cli, 'saved.wav')
                assert receipt['revision'] == staged['revision']
    assert cli('eval', '.')['revision'] == staged['revision']
    assert render(root, cli, 'reopened.wav')[1] == pcm
    play = json.loads(run(root, {**env, 'BMZ_PROFILE': 'play'}, exe, 'desk', '.', '--check-engine', '--json'))
    assert play['pcm_blake3'] == play['reference_blake3'] == receipt['pcm_blake3']
    assert play['seek']['finished'] and play['frames'] == 96000 and not play['missing_frames']
    handoff(root, cli, pcm, staged['performed']['melody']['tones'][0])


def inventory(root):
    entries = {}
    for p in root.rglob('*'):
        info = p.lstat()
        digest = sha256(p.read_bytes()).hexdigest() if stat.S_ISREG(info.st_mode) else None
        entries[str(p.relative_to(root))] = (info.st_mode, info.st_mtime_ns, digest)
    return entries


def rust_session(old, mz):
    # The two real Rust takes exercise both ordinary paths and media whose
    # legacy store prefix must change. A comment is not a listening vote.
    mix, reed = '.muzdesk/review/balance.wav', 'takes/reed.wav'
    for path, flags in ((mix, ()), (reed, ('--only', 'reed'))):
        (old / path).parent.mkdir(parents=True, exist_ok=True)
        mz('render', '.', '--no-daemon', '--fresh', '--section', 'refrain#2', '--bit-depth', '16',
           '--receipt', *flags, '-o', path)
    request = json.loads(mz('request', '.', '--prompt', 'Archive the second refrain',
                            '--candidate', f'mix:Full balance:{mix}', '--candidate', f'reed:Reed only:{reed}', '--json'))
    answer = json.loads(mz('request', '.', '--answer', request['ulid'], '--comment', 'Retain both prints.', '--json'))
    return {'requests': [request], 'answers': [answer]}


def imported_session(root, inbox, original, migration):
    request, = inbox['requests']
    answer, = inbox['answers']
    source, = original['requests']
    assert request['ulid'] == source['ulid'] and request['prompt'] == source['prompt'] and request['unverified']
    assert all(answer[k] == v for k, v in original['answers'][0].items())
    evidence = {row['reference']: row for row in migration['links'] if row['kind'] == 'decision audio'}
    hashes = set()
    for before, after in zip(source['candidates'], request['candidates'], strict=True):
        link = evidence[before['audio_path']]
        assert link['status'] == 'review' and 'unverified' in link['detail']
        assert link['candidate'] == before['id'] and after == {**before, 'audio_path': link['resolved']}
        proof, = [row for row in migration['links'] if row['kind'] == 'receipt audio'
                  and row['reference'] == before['audio_path']]
        assert proof['status'] == 'review' and 'SHA-256 matched' in proof['detail']
        assert proof['resolved'] == link['resolved']
        path = (root / after['audio_path']).resolve(strict=True)
        assert path.is_relative_to(root)
        raw = path.read_bytes()
        receipt = json.loads(path.with_suffix('.wav.receipt.json').read_bytes())
        assert sha256(raw).hexdigest() == receipt['file_sha256']
        pcm = interchange['record']['wav'](raw, 384000, 48000, 16)
        assert max(pcm.cast('h')) > 32
        hashes.add(sha256(pcm).digest())
    assert len(hashes) == 2


def rehearse(work, archive, profile, reference):
    install, old, root = work / 'moved installation', work / 'old work', work / 'new work'
    unpacked = work / 'unpacked'
    dist['extract'](archive, unpacked, profile)
    unpacked.rename(install)
    env = dist['environment'](work, install)
    exe = install / 'bin/bmz'
    old.mkdir()
    if profile == 'headless':
        for piece in (install / 'share/bmz/examples/decision').glob('*.mz'):
            shutil.copyfile(piece, old / piece.name)
    else:
        (old / 'spine.mz').write_text(SCORE)
    original = None
    if reference:
        private = work / 'reference user'
        private.mkdir()
        rust_env = dist['environment'](private, private)

        def mz(*args):
            return run(old, rust_env, reference, *args)

        if profile == 'headless':
            original = rust_session(old, mz)
    before = inventory(old)

    def cli(*args):
        return json.loads(run(root if root.exists() else work, env, exe, *args, '--json'))

    def rollback():
        assert inventory(old) == before
        if reference:
            mz('check', '.', '--no-daemon', '--json')
            if original:
                assert json.loads(mz('request', '.', '--json')) == original
            assert inventory(old) == before

    rollback()
    plan = cli('migrate', old, '--plan')
    assert plan['plan'] and not root.exists() and inventory(old) == before
    copied = cli('migrate', old, '--into', root)
    assert copied['verified'] and copied['writes'] == plan['writes']
    assert inventory(old) == before
    selected = {f['path']: f for f in copied['files'] if f['write']}
    assert set(selected) == {name for name, (_, _, digest) in before.items() if digest is not None}
    for name, f in selected.items():
        assert sha256((root / f['write']).read_bytes()).hexdigest() == f['sha256'] == before[name][2]
    # Neither the original location nor the first copy remains reachable
    # while using the new project, including through absolute media paths.
    root = root.rename(work / 'reopened session')
    offline = old.rename(work / 'offline original')
    try:
        if profile == 'headless':
            inbox = cli('request', '.')
            if original:
                imported_session(root, inbox, original, copied)
            headless(root, cli, inbox)
        else:
            full(root, cli, env, exe)
        assert json.loads((root / '.bmz/migration.json').read_bytes()) == copied
        assert not old.exists() and not Path(copied['destination']).exists()
    finally:
        offline.rename(old)
    rollback()
    print(f'{profile}: migrated, edited, reopened, verified exact audio and original source')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--dir', type=Path, default=TOOLS.parent / 'build/dist')
    parser.add_argument('--reference', type=Path, help='create a Rust request with two takes and verify rollback with mz')
    args = parser.parse_args()
    reference = args.reference.resolve(strict=True) if args.reference else None
    for profile in ('headless', 'full'):
        with tempfile.TemporaryDirectory(prefix='bmz rehearsal ') as tmp:
            rehearse(Path(tmp).resolve(), args.dir / f'bmz-linux-x86_64-{profile}.tar.gz', profile, reference)
    print('Cutover passed: blind files and receipt replay, Sketch review, silent Desk, DAWProject stem and MIDI; '
          + ('Rust request, media, receipts and rollback checked' if reference else 'Rust not run'))


if __name__ == '__main__':
    main()
