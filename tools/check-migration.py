#!/usr/bin/env python3
"""O3: copy a Rust-layout collaboration store, then read it through BMZ."""

import argparse
from base64 import b64encode
import hashlib
import json
import os
from pathlib import Path
import shutil
import struct
import subprocess
import tempfile
import wave


EXAMPLE = Path(__file__).resolve().parents[1] / 'examples' / 'decision'
NOTE, REQUEST, ANSWER, OLD, CHANGE, DONE, OP, LOST = (f'01ARZ3NDEKTSV4RRFFQ69G5FA{i}' for i in range(8))
MATCHED_WAVS = ('takes/voice.wav', '.muzdesk/review/A.wav', '.muzdesk/requests/A.wav',
                '.muzdesk/notes/A.WAVE', '.muzdesk/answers/A.WAV')


def inventory(root):
    return {p.relative_to(root): (p.lstat().st_mode, p.lstat().st_mtime_ns,
            os.readlink(p) if p.is_symlink() else p.read_bytes() if p.is_file() else None)
            for p in root.rglob('*')}


def tree_digest(root):
    digest = hashlib.sha256()
    for path in sorted(root.glob('*.mz')):
        for field in (path.name.encode(), path.read_bytes()):
            digest.update(len(field).to_bytes(8, 'big'))
            digest.update(field)
    return digest.hexdigest()


def states(root):
    # A sparse v2 state is legal. Opening the third-party binaries to look
    # inside a preset would be incorrect even when a DLL exists locally.
    def field(value):
        return struct.pack('<I', len(value)) + value

    def preset(kind, value):
        name = b'com.plausiblyreliable.muz2.' + kind
        return b'clap' + struct.pack('>I', len(name)) + name + value

    chunk = (b'MZDS\x02\x00\x00\x00' + field(b'synth.studio') + struct.pack('<I', 0)
             + field(b'{"voice_mode":"Poly","param_specs":[]}'))
    uid = b'112233445566778899AABBCCDDEEFF01'
    vst = (b'VST3\x01\x00\x00\x00' + uid + struct.pack('<Q', 52) + b'dataList'
           + struct.pack('<I4sQQ', 1, b'Comp', 48, 4))
    files = {
        'keys.clap-preset': preset(b'instrument', chunk),
        'incorrect.clap-preset': preset(b'fx', chunk),
        'broken.clap-preset': b'clap\xff\xff\xff\xff',
        'broken.state': chunk[:-1],
        'transport.state': b'MZV3' + field(b'comp') + b'ctrl',
        'short.state': b'MZV3\x09\x00\x00\x00x',
        'voice.vstpreset': vst,
        'bad.vstpreset': vst[:-1],
        'metadata.state.json': json.dumps({'format': 'mz-plugin-state',
                                           'component': b64encode(chunk).decode()}).encode(),
        'user.raw': chunk,
    }
    for name, data in files.items():
        (root / name).write_bytes(data)


def receipt_fixtures(root):
    voice = root / 'takes/voice.wav'
    digest = hashlib.sha256(voice.read_bytes()).hexdigest()
    matched = json.dumps({'version': 1, 'file_sha256': digest, 'warnings': ['USER-SECRET']}, indent=2) + '\n'
    for path in (*MATCHED_WAVS, '.cache/old.wav', 'takes/orphan.wav', '.muzdesk/review/unpaired.wav'):
        (root / (path + '.receipt.json')).write_text(matched)
    for name, text in [('stale.WAV', json.dumps({'file_sha256': '0' * 64})),
                       ('bad.wav', matched + 'garbage'), ('absent_hash.wav', '{"version":1}'),
                       ('ambiguous.wav', '{"file_sha256":"%s","file_sha256":"%s"}' % (digest, '0' * 64))]:
        shutil.copyfile(voice, root / 'takes' / name)
        (root / 'takes' / (name + '.receipt.json')).write_text(text)
    for name in ('voice.json', 'voice.wav.json', 'voice.receipt.json', 'voice.wav.receipt.json.bak'):
        (root / 'takes' / name).write_text(matched)


def check_receipt(report, old, wav, detail, new=None):
    files = {row['path']: row for row in report['files']}
    proof = wav + '.receipt.json'
    sidecar = files[proof]
    assert sidecar['kind'] == 'WAV receipt' and sidecar['status'] == 'review'
    assert detail in sidecar['detail'] and 'unverified' in sidecar['detail']
    assert sidecar['write'] == files[wav]['write'] + '.receipt.json'
    link, = [row for row in report['links'] if row['kind'] == 'receipt audio' and row['source'] == proof]
    assert link['status'] == 'review' and link['reference'] == wav and link['resolved'] == files[wav]['write']
    assert detail in link['detail']
    for name in (wav, proof):
        row = files[name]
        data = (old / name).read_bytes()
        assert row['write'] in report['writes'] and row['sha256'] == hashlib.sha256(data).hexdigest()
        if new:
            assert (new / row['write']).read_bytes() == data


def check_evidence(report, old, new=None):
    for wav in MATCHED_WAVS:
        check_receipt(report, old, wav, 'SHA-256 matched', new)
    check_receipt(report, old, 'takes/stale.WAV', 'SHA-256 mismatch', new)
    for wav in ('takes/bad.wav', 'takes/absent_hash.wav', 'takes/ambiguous.wav'):
        check_receipt(report, old, wav, 'missing or invalid', new)
    files = {row['path']: row for row in report['files']}
    orphan = files['takes/orphan.wav.receipt.json']
    assert orphan['status'] == 'review' and 'no selected WAV' in orphan['detail']
    assert any(row['kind'] == 'receipt audio' and row['source'] == orphan['path']
               and row['status'] == 'missing' for row in report['links'])
    archived = files['.muzdesk/review/unpaired.wav.receipt.json']
    assert archived['status'] == 'review' and 'no selected WAV' in archived['detail']
    assert archived['write'] == '.bmz/legacy/review/unpaired.wav.receipt.json'
    if new:
        assert (new / archived['write']).read_bytes() == (old / archived['path']).read_bytes()
    for path in ('.cache/old.wav', '.cache/old.wav.receipt.json'):
        assert files[path]['status'] == 'review' and 'excluded' in files[path]['detail']
    for name in ('takes/orphan.wav.receipt.json', '.cache/old.wav', '.cache/old.wav.receipt.json',
                 'takes/voice.json', 'takes/voice.wav.json', 'takes/voice.receipt.json', 'takes/voice.wav.receipt.json.bak'):
        assert not files[name]['write'] and name not in report['writes']
        if new:
            assert not (new / name).exists()


def make_store(root, marker):
    for name in ('notes', 'requests', 'answers', 'operations', 'changes/superseded', 'changes/applied',
                 'changes/discarded', 'review', 'tmp'):
        (root / '.muzdesk' / name).mkdir(parents=True)
    for src in EXAMPLE.glob('*.mz'):
        shutil.copyfile(src, root / src.name)
    with (root / 'spine.mz').open('ab') as source:
        source.write(b'\r\n// preserve this comment, tabs\tand CRLF\r\n')
    (root.parent / 'shared.mz').write_text('let shared = 12\n')
    (root / 'scratch').mkdir()
    (root / 'scratch/bench.mz').write_text('use "../../shared.mz" as shared\nuse "missing.mz" as lost\n')
    for name in (*MATCHED_WAVS, '.cache/old.wav', 'vault/private.wav'):
        audio = root / name
        audio.parent.mkdir(exist_ok=True)
        with wave.open(str(audio), 'wb') as out:
            out.setparams((1, 2, 48000, 0, 'NONE', ''))
            out.writeframes(b'\x03\x00\x02\x00' * 128)
    receipt_fixtures(root)
    (root / 'patch.bin').write_bytes(b'\x00\xffstate\x80\x00')
    states(root)
    (root / 'plugins.json').write_text(json.dumps({
        'pad': {'path': '../synth.clap', 'state': 'patch.bin'},
        'keys': {'path': '../old.clap', 'state': 'keys.clap-preset'},
        'user': {'path': '../old.clap', 'default_state_path': 'user.raw'},
    }))
    (root / 'vocals.json').write_text(json.dumps({'default_backend': 'probe', 'backends': {
        'probe': {'command': ['/usr/bin/touch', str(marker)], 'extra_args': ['PRIVATE-COMMAND-ARG']}},
        'default_prompt_dir': 'takes', 'direct': 'voice.wav',
        'voices': {'alto': {'prompt_wav': 'takes/voice.wav'}, 'soprano': 'new.wav',
                   'bass': {'prompt': 'voice.wav', 'prompt_meta': 'note.meta', 'depends': ['tag.index'],
                            'text': 'PRIVATE-COMMAND-ARG'}}}))
    desk = root / '.muzdesk'
    (desk / 'state.toml').write_text(f'''revision = 9
applied = ["{DONE}"]
discarded = []
[superseded]
{OLD} = "{CHANGE}"
[[reviewed.{CHANGE}]]
proposal = "reed.gain_db -12 → -9"
source = "reference winds"
affected = ["reed.gain_db (control)", "reed plays reed_line"]
''')
    (desk / f'operations/{OP}.toml').write_text(f'sha256 = "{hashlib.sha256(b"request").hexdigest()}"\n')
    for kind, uid in (('changes', CHANGE), ('changes/superseded', OLD), ('changes/applied', DONE)):
        (desk / kind / f'{uid}.toml').write_text(f'''ulid = "{uid}"
base_revision = 9
base_tree_digest = "{tree_digest(root)}"
summary = "Lift the reed"
target_file = "."
[[mutations]]
[mutations.Param]
scope = "Local"
node_path = "reed"
param = 0
param_id = "gain_db"
from_value = -12.0
to_value = -9.0
''')
    (desk / f'notes/{NOTE}.toml').write_text(f'''ulid = "{NOTE}"
base_revision = 8
section = "refrain#2"
part_id = "reed_line"
body = "Check the breath\\nthen the attack"
attached_changes = ["{CHANGE}", "{LOST}"]
[span]
start = 12
end = 64
''')
    (desk / f'requests/{REQUEST}.toml').write_text(f'''blind = true
ulid = "{REQUEST}"
base_revision = 9
prompt = "Which attack?"
[[candidates]]
id = "A"
label = "First"
audio_path = ".muzdesk/review/A.wav"
recommended = true
[[candidates]]
id = "B"
label = "Second"
audio_path = "takes/missing.wav"
recommended = false
''')
    (desk / f'answers/{ANSWER}.toml').write_text(f'''ulid = "{ANSWER}"
request_ulid = "{REQUEST}"
chosen_candidate_id = "A"
comment = "Keep the room."
''')


def qualify(temp, binary, reference):
    old, new, marker = temp / 'old', temp / 'copy', temp / 'never-run'
    make_store(old, marker)
    env = {k: v for k, v in os.environ.items() if not k.startswith(('MZ_', 'BMZ_', 'XDG_'))}
    env.update(HOME=str(temp), XDG_CONFIG_HOME=str(temp / 'config'), XDG_CACHE_HOME=str(temp / 'cache'))
    settings = temp / 'config/mz/plugins.json'
    settings.parent.mkdir(parents=True)
    settings.write_text('{"external":{"path":"../absent.clap","extra_args":["USER-SECRET"]}}')
    override = temp / 'override.json'
    override.write_text('{"default_backend":"builtin"}')
    env['MZ_VOCAL_CONFIG'] = '  ~/override.json  '
    voices = settings.with_name('voices.json')
    voices.write_text('{"voices":{"extra":{"prompt_wav":"fallback.wav","prompt_text":"USER-SECRET"}}}')
    vocals = settings.with_name('vocals.json')
    vocals.write_text('{"voices":{"second":"other.wav"}}')
    (settings.parent / 'fallback.wav').write_bytes(b'USER-SECRET')
    external = inventory(settings.parent)

    def cli(*args, reject=False):
        p = subprocess.run([binary, *args, '--json'], cwd=temp, env=env, capture_output=True, text=True, timeout=15)
        assert (p.returncode != 0) == reject, (args, p.returncode, p.stdout, p.stderr)
        assert 'PRIVATE-COMMAND-ARG' not in p.stdout and 'USER-SECRET' not in p.stdout and not marker.exists()
        if not reject:
            return json.loads(p.stdout)

    before = inventory(old)
    plan = cli('migrate', 'old', '--plan')
    assert inventory(old) == before and not new.exists() and plan['plan'] and not plan['verified']
    check_evidence(plan, old)
    assert any(l['reference'] == '../../shared.mz' and l['status'] == 'external' for l in plan['links'])
    assert any(l['reference'] == 'missing.mz' and l['status'] == 'missing' for l in plan['links'])
    assert any(l['reference'] == LOST and l['status'] == 'missing' for l in plan['links'])
    assert any(l['reference'] == str(settings) and l['kind'] == 'configuration' for l in plan['links'])
    configs = [row['reference'] for row in plan['links'] if row['kind'] == 'configuration']
    for config in (override, voices, vocals):
        assert configs.count(str(config)) == 1
    for config, prompt in ((voices, 'fallback.wav'), (vocals, 'other.wav')):
        row, = [l for l in plan['links'] if l['kind'] == 'prompt_wav' and l['source'] == str(config)]
        assert row['status'] == 'external' and row['resolved'] == str(settings.parent / prompt)
        assert not any(path.endswith(prompt) for path in plan['writes'])
    # Vocal overrides are additive and deduplicated. A plugin override, by
    # contrast, remains exclusive even when it has no configured aliases.
    env.update(MZ_VOCAL_CONFIG=str(voices), MZ_PLUGIN_CONFIG=str(override))
    alternate = cli('migrate', 'old', '--plan')
    config_paths = [l['reference'] for l in alternate['links'] if l['kind'] == 'configuration']
    assert config_paths.count(str(voices)) == 1 and str(settings) not in config_paths
    assert str(override) in config_paths and inventory(old) == before
    del env['MZ_PLUGIN_CONFIG']
    env['MZ_VOCAL_CONFIG'] = '  ~/override.json  '
    assert any(l['reference'] == 'patch.bin' and l['resolved'] == 'patch.bin' for l in plan['links'])
    prompts = sorted((l['reference'], l['resolved'], l['status']) for l in plan['links'] if l['kind'] == 'prompt_wav')
    assert ('new.wav', 'takes/new.wav', 'missing') in prompts
    assert ('takes/voice.wav', 'takes/voice.wav', 'preserved') in prompts
    assert prompts.count(('voice.wav', 'takes/voice.wav', 'preserved')) == 2
    assert {'tag.index', 'note.meta'} <= {l['reference'] for l in plan['links'] if l['status'] == 'missing'}
    assert 'PRIVATE-COMMAND-ARG' not in json.dumps(plan)
    details = {f['path']: f['detail'] for f in plan['files'] if f['kind'] == 'plugin state' and f['status'] == 'review'}
    for name in ('keys.clap-preset', 'metadata.state.json', 'user.raw'):
        assert 'MZDS v2 instrument' in details[name] and 'synth.studio' in details[name], details
    for name in ('incorrect.clap-preset', 'broken.clap-preset', 'short.state', 'bad.vstpreset', 'broken.state'):
        assert 'invalid' in details[name], details
    assert 'MZV3' in details['transport.state'] and 'VST3' in details['voice.vstpreset']
    assert 'opaque' in details['patch.bin'] and 'JSON envelope' in details['metadata.state.json']
    assert any(l['reference'] == 'keys.clap-preset' and l['status'] == 'preserved' for l in plan['links'])
    assert any(l['reference'] == 'takes/missing.wav' and l['status'] == 'missing' for l in plan['links'])
    cli('migrate', old, reject=True)
    cli('migrate', old, '--plan', '--into', new, reject=True)
    cli('migrate', old, '--into', old / 'nested', reject=True)
    assert inventory(old) == before
    existing = temp / 'existing'
    existing.mkdir()
    cli('migrate', old, '--into', existing, reject=True)
    assert not list(existing.iterdir())
    (temp / 'link').symlink_to(existing, target_is_directory=True)
    cli('migrate', old, '--into', temp / 'link/new', reject=True)
    assert not list(existing.iterdir())
    (old / 'link.mz').symlink_to(temp / 'shared.mz')
    cli('migrate', old, '--into', new, reject=True)
    (old / 'link.mz').unlink()
    # The receipt must pass the same no-link and JSON size checks as other
    # selected evidence; never silently omit it and publish audio alone.
    test_wav = old / 'takes/unsafe.wav'
    shutil.copyfile(old / 'takes/voice.wav', test_wav)
    sidecar = test_wav.with_suffix('.wav.receipt.json')
    sidecar.symlink_to('voice.wav.receipt.json')
    linked = inventory(old)
    cli('migrate', old, '--plan', reject=True)
    cli('migrate', old, '--into', new, reject=True)
    assert inventory(old) == linked and not new.exists()
    sidecar.unlink()
    with sidecar.open('wb') as out:
        out.truncate(64 * 1024 * 1024 + 1)
    large = sidecar.stat()
    cli('migrate', old, '--plan', reject=True)
    cli('migrate', old, '--into', new, reject=True)
    assert (sidecar.stat().st_size, sidecar.stat().st_mtime_ns) == (large.st_size, large.st_mtime_ns)
    assert not new.exists() and not list(temp.glob('.bmz-migrate-*'))
    sidecar.unlink()
    test_wav.unlink()
    transaction = old / '.muzdesk/pending.json'
    transaction.write_text('[{"path":"spine.mz","contents":"do not replay"}]')
    interrupted = inventory(old)
    cli('migrate', old, '--plan', reject=True)
    cli('migrate', old, '--into', new, reject=True)
    assert interrupted == inventory(old) and not new.exists()
    transaction.unlink()
    # Raw review file forces a file-vs-directory collision with the *generated*
    # change index after the other files have already been privately staged.
    collision = old / '.muzdesk/changes.json'
    collision.mkdir()
    (collision / 'ref.wav').write_bytes(b'unique edit')
    broken = inventory(old)
    cli('migrate', old, '--into', new, reject=True)
    assert inventory(old) == broken and not new.exists() and not list(temp.glob('.bmz-migrate-*'))
    shutil.rmtree(collision)
    before = inventory(old)
    copy = cli('migrate', old, '--into', new)
    assert copy['verified'] and copy['writes'] == plan['writes'] and inventory(old) == before
    assert json.loads((new / '.bmz/migration.json').read_text()) == copy
    check_evidence(copy, old, new)
    assert not list(new.rglob('fallback.wav')) and not list(new.rglob('override.json'))
    assert inventory(settings.parent) == external
    assert not any((new / name).exists() for name in ('.muzdesk', '.cache', 'vault', 'plugins.json', 'vocals.json'))
    for f in copy['files']:
        if f['write']:
            content = (new / f['write']).read_bytes()
            assert content == (old / f['path']).read_bytes() and hashlib.sha256(content).hexdigest() == f['sha256']
    assert (new / 'patch.bin').read_bytes() == (old / 'patch.bin').read_bytes()
    for state in details:
        assert (new / state).read_bytes() == (old / state).read_bytes()
    assert (new / f'.bmz/legacy/operations/{OP}.toml').is_file()
    assert (new / '.bmz/legacy/state.toml').read_bytes() == (old / '.muzdesk/state.toml').read_bytes()
    notes = cli('note', new, '--no-daemon')
    assert notes[0]['ulid'] == NOTE and notes[0]['body'] == 'Check the breath\nthen the attack'
    assert notes[0]['span'] == {'start': 12, 'end': 64, 'unit': 'ticks'} and notes[0]['attached_changes'] == [CHANGE, LOST]
    inbox = cli('request', new, '--no-daemon')
    assert [row['ulid'] for row in notes] == [NOTE]
    assert [row['ulid'] for row in inbox['requests']] == [REQUEST]
    assert [row['ulid'] for row in inbox['answers']] == [ANSWER]
    assert inbox['answers'][0]['chosen_candidate_id'] == '1' and inbox['answers'][0]['comment'] == 'Keep the room.'
    candidates = inbox['requests'][0]['candidates']
    assert [c['id'] for c in candidates] == ['1', '2']
    assert all(not c['recommended'] for c in candidates)
    assert all(c['audio_path'] is None for c in candidates), 'blind request exposed a source path'
    attachment = next(link for link in copy['links'] if link['reference'] == '.muzdesk/review/A.wav')
    assert attachment['status'] == 'preserved'
    assert (new / attachment['resolved']).read_bytes() == (old / '.muzdesk/review/A.wav').read_bytes()
    # Only the reserved WAV evidence suffix is skipped. Malformed records
    # must still stop the reader rather than silently lose an inbox item.
    record = new / f'.bmz/legacy/requests/{REQUEST}.json'
    saved = record.read_bytes()
    record.write_text('{')
    cli('request', new, '--no-daemon', reject=True)
    record.write_bytes(saved)
    assert cli('request', new, '--no-daemon') == inbox
    changes = cli('changes', 'list', new, '--all', '--no-daemon')
    legacy = {row['id']: row for row in changes['legacy']}
    assert not changes['changes'] and legacy[OLD]['superseded_by'] == CHANGE and legacy[DONE]['status'] == 'applied'
    assert legacy[CHANGE]['base_check'] == 'matched' and 'unverified' in legacy[CHANGE]['review']
    cli('eval', new, '--change', CHANGE, reject=True)
    cli('migrate', old, '--into', new, reject=True)
    (new / 'spine.mz').write_text('// later work only in BMZ\n')
    assert inventory(old) == before and not marker.exists()
    assert cli('eval', old)['tracks'][0]['gain_db'] == -12
    assert inventory(old) == before and not marker.exists()

    if reference:
        source, destination = temp / 'rust-original', temp / 'rust-copy'
        source.mkdir()
        (source / 'piece.mz').write_text('piece original\nmeter 4/4\ntempo 120bpm\nform verse:1\ntail 0s\n'
                                         'part keys : Poly { score { | c4:w | } }\n'
                                         'track keys = keys -> synth.studio() -> master\n')
        subprocess.run([reference, 'render', 'piece.mz', '--no-daemon', '--fresh', '--receipt', '-o', 'take.wav'],
                       cwd=source, env=env, capture_output=True, check=True, timeout=15)
        proof = json.loads((source / 'take.wav.receipt.json').read_bytes())
        assert proof['file_sha256'] == hashlib.sha256((source / 'take.wav').read_bytes()).hexdigest()
        original = inventory(source)
        proposal = cli('migrate', source, '--plan')
        assert not proposal['verified'] and not destination.exists() and inventory(source) == original
        check_receipt(proposal, source, 'take.wav', 'SHA-256 matched')
        migrated = cli('migrate', source, '--into', destination)
        assert migrated['verified'] and migrated['writes'] == proposal['writes']
        check_receipt(migrated, source, 'take.wav', 'SHA-256 matched', destination)
        assert inventory(source) == original and not list(temp.glob('.bmz-migrate-*'))
        print('Rust render: original WAV and adjacent receipt preserved without granting review')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('--reference', type=Path, help='render a native WAV and receipt with the original Rust mz')
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix='bmz-migrate-') as directory:
        qualify(Path(directory), args.binary.resolve(strict=True), args.reference.resolve(strict=True) if args.reference else None)
    print('Migration passed: original intact, evidence reopened, isolated publication and rollback verified')
