"""Qualify Linux metadata refusal and durable user-operation replay across processes."""

import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys
import tempfile


BMZ = Path(sys.argv[1]).resolve()
EXAMPLE = Path(__file__).resolve().parents[1] / 'examples' / 'decision'


def run(root, *args, status=0):
    p = subprocess.run([BMZ, *args], cwd=root, capture_output=True, timeout=15)
    if p.returncode != status:
        raise AssertionError((args, p.returncode, p.stdout, p.stderr))
    return p.stdout


def metadata(root):
    source = root / 'score.mz'
    before = b'let   amount=  50% // keep\n'
    source.write_bytes(before)
    source.chmod(0o640)
    original = source.stat()
    journal = root / '.bmz' / 'journal'

    # Unsupported metadata must not disappear even when its file is writable.
    os.setxattr(source, 'user.bmz-probe', b'keep')
    run(root, 'fmt', source.name, status=4)
    assert os.getxattr(source, 'user.bmz-probe') == b'keep'
    os.removexattr(source, 'user.bmz-probe')
    alias = root / 'alias'
    os.link(source, alias)
    run(root, 'fmt', source.name, status=4)
    alias.unlink()
    source.chmod(0o440)
    run(root, 'fmt', source.name, status=4)
    assert source.stat().st_ino == original.st_ino and source.read_bytes() == before
    assert not (journal / 'redo').exists() and not (journal / 'revision').exists()

    source.chmod(0o640)
    with source.open('r+b') as editor:
        run(root, 'fmt', source.name)
        after = source.stat()
        assert after.st_ino != original.st_ino
        assert (after.st_uid, after.st_gid, stat.S_IMODE(after.st_mode)) == (original.st_uid, original.st_gid, 0o640)
        canonical = source.read_bytes()
        assert canonical != before and b'// keep' in canonical
        editor.write(b'late save')
        editor.truncate()
        editor.flush()
        os.fsync(editor.fileno())
    assert source.read_bytes() == canonical
    assert (journal / 'before-1-0').read_bytes() == b'late save'


def replay(root):
    for file in EXAMPLE.glob('*.mz'):
        shutil.copyfile(file, root / file.name)
    journal = root / '.bmz' / 'journal'
    stage = ('stage', '.', '--node=reed', '--param=gain_db', '--from=-12', '--local',
             '--summary=Lift', '--op-id=journal-1', '--no-daemon', '--json')
    first = json.loads(run(root, *stage, '--to=-9'))
    assert first['change']
    generation = (journal / 'revision').read_bytes()
    proof = {file.name: file.read_bytes() for file in journal.glob('user-*')}
    assert len(proof) == 1
    # Reopen after a lost response. A different command under the same ID may
    # not overwrite the first command's exact result or advance the journal.
    run(root, *stage, '--to=-7', status=4)
    assert json.loads(run(root, *stage, '--to=-9')) == first
    assert (journal / 'revision').read_bytes() == generation
    assert {file.name: file.read_bytes() for file in journal.glob('user-*')} == proof
    assert not (journal / 'redo').exists()


with tempfile.TemporaryDirectory(prefix='bmz-journal-') as base:
    for case in (metadata, replay):
        project = Path(base) / case.__name__
        project.mkdir()
        case(project)
print('Journal passed: metadata, alias refusal, displaced editor save, replay and command conflict')
