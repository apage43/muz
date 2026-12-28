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


def promoted_selection(root):
    spine = root / 'spine.mz'
    lead = root / 'lead.mz'
    spine.write_text('piece ensemble\nform a:1\n')
    lead.write_text('part melody = note(C4)\ntrack lead = melody -> synth.studio() -> master @ -12dB\n')
    current = root / 'current'
    journal = root / '.bmz' / 'journal'
    options = ('--node=lead', '--param=gain_db', '--from=-12', '--to=-9', '--local',
               '--summary=Lift', '--op-id=selected', '--no-daemon', '--json')
    for target in (lead, spine):
        current.symlink_to(target.name)
        refusal = json.loads(run(root, 'stage', current.name, *options, status=4))
        assert 'current' in refusal['error']['message']
        assert not (journal / 'redo').exists() and not (journal / 'revision').exists()
        assert not list(journal.glob('user-*')) and not list((root / '.bmz').glob('change-*'))
        current.unlink()
    # A refused alias must not reserve the operation or block a direct retry.
    direct = ('stage', lead.name, *options)
    staged = json.loads(run(root, *direct))
    assert staged['change'] and staged['draft']['primary_file'] == spine.name
    assert json.loads(run(root, *direct)) == staged
    assert (journal / 'revision').read_text() == '1' and len(list(journal.glob('user-*'))) == 1


def import_priority(root):
    # Publication itself must not be allowed to create a file at a higher
    # priority than the dependency used to compile the proposed addition.
    sub = root / 'sub'
    sub.mkdir()
    (root / 'spine.mz').write_text('piece guarded\nuse "sub/helper.mz" as h\nform a:1\n'
                                  'part line = note(h.pitch, 1beats)\n'
                                  'track lead = line -> synth.studio() -> master\n')
    (sub / 'helper.mz').write_text('use "common.mz" as shared\nlet pitch = shared.key_note\n')
    common = root / 'common.mz'
    common.write_text('let key_note = C4\n')
    common.chmod(0o444)
    before = common.stat()
    run(root, 'dawproject', '.', '-o', 'line.mid')
    args = ('import', 'midi', 'line.mid', '--piece', '.', '--part', 'copy', '--no-daemon', '-o')
    run(root, *args, 'sub/common.mz', status=4)
    journal = root / '.bmz' / 'journal'
    assert not (sub / 'common.mz').exists()
    assert not (journal / 'redo').exists() and not (journal / 'revision').exists()
    run(root, *args, 'sub/copy.mz')
    assert 'part copy' in (sub / 'copy.mz').read_text()
    assert (journal / 'revision').read_text() == '1' and not (journal / 'redo').exists()
    assert common.read_text() == 'let key_note = C4\n'
    assert (common.stat().st_ino, common.stat().st_ctime_ns) == (before.st_ino, before.st_ctime_ns)


with tempfile.TemporaryDirectory(prefix='bmz-journal-') as base:
    for case in (metadata, replay, promoted_selection, import_priority):
        project = Path(base) / case.__name__
        project.mkdir()
        case(project)
print('Journal passed: metadata, alias refusal, displaced editor save, replay, command conflict and import priority')
