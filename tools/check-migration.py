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
FREEZE = '.muz-freeze/' + 'a' * 64
PHRASE = 'old phrases/' + 'b' * 64 + '.wav'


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

    # Rust 83b2a9d..1fc1f47: raw DeviceState (even for .clap-preset),
    # including every named slot and no param_specs member.
    def legacy(kind, params, patch=None):
        tail = json.dumps(dict(voice_mode='Poly', patch=patch, asset_path=None), separators=(',', ':')).encode()
        slots = b''.join(struct.pack('<H', i) + field(name) + struct.pack('<f', value)
                         for i, (name, value) in enumerate(params))
        return b'MZDS' + struct.pack('<HH', 1, 0) + field(kind) + struct.pack('<I', len(params)) + slots + field(tail)

    drums = legacy(b'synth.drums', [(b'gain_db', -12)])
    comp = legacy(b'fx.comp', [(b'threshold_db', -24), (b'ratio', 2), (b'attack_ms', 15),
                               (b'release_ms', 70), (b'makeup_db', 3)])
    patch = legacy(b'patch.USER-SECRET', [(b'level', 0.25)], dict(name='USER-SECRET', state_f32_slots=0,
                   delay_line_slots=0, ops=[{'Param': 0}], out_left=0, out_right=0))
    chunk = (b'MZDS\x02\x00\x00\x00' + field(b'synth.studio') + struct.pack('<I', 0)
             + field(b'{"voice_mode":"Poly","param_specs":[]}'))
    uid = b'112233445566778899AABBCCDDEEFF01'
    vst = (b'VST3\x01\x00\x00\x00' + uid + struct.pack('<Q', 52) + b'dataList'
           + struct.pack('<I4sQQ', 1, b'Comp', 48, 4))
    files = {
        'keys.clap-preset': preset(b'instrument', chunk),
        'node1.clap-preset': drums,
        'comp.state': comp,
        'wrapped-v1.clap-preset': preset(b'fx', comp),
        'wrong-role-v1.clap-preset': preset(b'fx', drums),
        'foreign.clap-preset': preset(b'unrelated', drums),
        'patch-v1.clap-preset': patch,
        'forged-v1.state': comp.replace(b'attack_ms', b'attacK_ms'),
        'partial-v1.clap-preset': comp[:-1],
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


def check_archive(report, old, new=None):
    files = {row['path']: row for row in report['files']}
    for name, role, kind in (('node1.clap-preset', 'instrument', 'synth.drums'),
                             ('comp.state', 'FX', 'fx.comp'), ('wrapped-v1.clap-preset', 'FX', 'fx.comp')):
        row = files[name]
        assert row['kind'] == 'plugin state' and row['status'] == 'review'
        assert f'MZDS v1 {role}' in row['detail'] and kind in row['detail'] and 'audition' in row['detail']
    assert 'no CLAP envelope' in files['node1.clap-preset']['detail']
    assert 'unrelated plugin ID' in files['foreign.clap-preset']['detail']
    for name in ('wrong-role-v1.clap-preset', 'patch-v1.clap-preset', 'forged-v1.state', 'partial-v1.clap-preset'):
        detail = files[name]['detail']
        assert 'MZDS v1 invalid or unsupported' in detail and 'audition' not in detail
    paths = {str(p.relative_to(old)) for p in old.rglob('*') if p.is_file()}
    # A private subtree is one explicit exclusion. Caches, including Rust
    # freezes and a custom phrase-cache directory, are inventoried per file.
    assert set(files) == paths - {'vault/private.wav'} | {'vault'}
    assert files['vault']['kind'] == 'excluded directory'
    assert report['excluded_entries'] == sum(not f['write'] for f in files.values())
    assert all(f['detail'] for f in files.values() if not f['write'])
    for name in (FREEZE + '.toml', FREEZE + '-' + 'c' * 64 + '.wav', PHRASE, PHRASE + '.receipt.json',
                 'previews/unfinished.mz'):
        row = files[name]
        assert row['kind'] == 'cache' and row['status'] == 'review'
        assert not row['write'] and not row['sha256']
    links = report['links']
    assert any(l['kind'] == 'receipt audio' and l['reference'] == PHRASE and l['status'] == 'review'
               and not l['resolved'] and 'excluded' in l['detail'] for l in links)
    for name in ('desk.toml', 'plugins.json', 'vocals.json'):
        row = files[name]
        assert row['status'] == 'review' and row['write'] == '.bmz/legacy/config/' + name
        assert 'not activated' in row['detail']
    assert {l['reference'] for l in links if l['kind'] == 'library'} == {'~/old scores', '/other/library'}
    profiles = [l for l in links if l['source'] == 'profiles/voices.json']
    assert sorted((l['reference'], l['resolved'], l['status']) for l in profiles if l['kind'] == 'prompt_meta') == [
        ('../.cache/timing.json', 'profiles/.cache/timing.json', 'review'),
        ('alias.meta', 'profiles/guides/alias.meta', 'preserved'),
        ('fallback.json', 'profiles/fallback.json', 'preserved'),
        ('profiles/guides/second.meta.json', 'profiles/guides/second.meta.json', 'preserved'),
        ('timing.json', 'profiles/guides/timing.json', 'preserved'),
    ]
    pin, = [l for l in profiles if l['kind'] == 'depends']
    assert pin['resolved'] == 'profiles/timing.json'
    for name in ('guides/timing.json', 'guides/alias.meta', 'fallback.json', 'guides/second.meta.json'):
        row = files['profiles/' + name]
        assert row['kind'] == 'prompt metadata' and row['status'] == 'review' and row['write'] == row['path']
    for name in ('timing.json', 'guides/ignored.json', 'guides/lead.meta.json', '.cache/timing.json'):
        assert not files['profiles/' + name]['write']
    assert files['profiles/.cache/timing.json']['status'] == 'review'
    assert any(l['kind'] == 'prompt_meta' and l['reference'] == 'note.meta'
               and l['resolved'] == 'takes/note.meta' and l['status'] == 'missing' for l in links)
    for name in (f'operations/{OP}.toml', 'state.toml', f'changes/{CHANGE}.toml', 'approvals/mix.json'):
        row = files['.muzdesk/' + name]
        assert row['status'] == 'review' and row['write'] == '.bmz/legacy/' + name
    assert files['old.dawproject']['write'] == 'old.dawproject'
    assert files['.muzdesk/requests/outboard.state.json']['write'] == '.bmz/legacy/evidence/requests/outboard.state.json'
    assert 'raw evidence only' in files[f'.muzdesk/changes/{LOST}.toml']['detail']
    assert 'raw evidence only' in files[f'.muzdesk/requests/other/{REQUEST}.toml']['detail']
    for kind, ref, archive in (('request', REQUEST, f'requests/{REQUEST}.json'),
                               ('vote', REQUEST + ':A', f'requests/{REQUEST}.json'),
                               ('review', CHANGE, f'changes/{CHANGE}.toml'),
                               ('successor', CHANGE, f'changes/{CHANGE}.toml')):
        link, = [l for l in links if l['kind'] == kind and l['reference'] == ref]
        assert link['status'] == 'review' and link['resolved'] == '.bmz/legacy/' + archive
    assert any(l['kind'] == 'shared bus approval' and l['reference'] == 'air' and l['status'] == 'review' for l in links)
    audio, = [l for l in links if l['kind'] == 'change recording']
    assert audio['status'] == 'review' and audio['resolved'] == 'takes/voice.wav' and 'SHA-256 matched' in audio['detail']
    assert any(l['kind'] == 'decision audio' and l['candidate'] == 'A' and 'unverified' in l['detail'] for l in links)
    for row in files.values():
        if row['write']:
            data = (old / row['path']).read_bytes()
            assert row['write'] in report['writes'] and row['sha256'] == hashlib.sha256(data).hexdigest()
            if new:
                assert (new / row['write']).read_bytes() == data
    if new:
        assert sorted(report['writes']) == sorted(str(p.relative_to(new)) for p in new.rglob('*') if p.is_file())


def check_legacy_fences(temp, cli):
    # Old untargeted records used Rust's component-ordered recursive tree;
    # a vanished explicit target must not match the surviving spine instead.
    root = temp / 'project'
    changes = root / '.muzdesk/changes'
    changes.mkdir(parents=True)
    (root / 'spine').mkdir()
    (root / 'spine.mz').write_text('// top\n')
    (root / 'spine/cut.mz').write_text('// cut\n')
    digest = hashlib.sha256()
    for name in ('spine/cut.mz', 'spine.mz'):
        for field in (name.encode(), (root / name).read_bytes()):
            digest.update(len(field).to_bytes(8, 'big'))
            digest.update(field)
    for uid, base, target in ((OLD, digest.hexdigest(), ''), (LOST, tree_digest(root), 'target_file = "removed.mz"\n')):
        (changes / (uid + '.toml')).write_text(f'ulid = "{uid}"\nsummary = "Historical edit"\nbase_revision = 0\n'
                                              f'base_tree_digest = "{base}"\n{target}mutations = []\n')
    before = inventory(root)
    report = cli('migrate', root, '--plan')
    assert {c['id']: c['base_check'] for c in report['changes']} == {OLD: 'matched', LOST: 'unverified'}
    assert inventory(root) == before


def make_store(root, marker):
    for name in ('notes', 'requests', 'answers', 'operations', 'changes/superseded', 'changes/applied',
                 'changes/discarded', 'review', 'tmp', 'approvals', 'requests/other'):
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
    (root / '.muz-freeze').mkdir()
    (root / (FREEZE + '.toml')).write_text('key = "' + 'a' * 64 + '"\npcm_sha256 = "' + 'c' * 64 + '"\n')
    shutil.copyfile(root / 'takes/voice.wav', root / (FREEZE + '-' + 'c' * 64 + '.wav'))
    (root / PHRASE).parent.mkdir()
    for suffix in ('', '.receipt.json'):
        shutil.copyfile(root / ('takes/voice.wav' + suffix), root / (PHRASE + suffix))
    (root / 'previews').mkdir()
    (root / 'previews/unfinished.mz').write_text('// unique source, not disposable\n')
    (root / 'old.dawproject').write_bytes(b'PK\x03\x04archived handoff')
    (root / 'desk.toml').write_text('default_library = "~/old scores"\nlibraries = ["/other/library"]\n')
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
    profiles = root / 'profiles'
    (profiles / 'guides').mkdir(parents=True)
    (profiles / '.cache').mkdir()
    for name in ('lead', 'second'):
        shutil.copyfile(root / 'takes/voice.wav', profiles / f'guides/{name}.wav')
    for name in ('guides/timing.json', 'guides/alias.meta', 'fallback.json', 'guides/second.meta.json',
                 'timing.json', 'guides/ignored.json', 'guides/lead.meta.json', '.cache/timing.json'):
        (profiles / name).write_text(json.dumps({'text': 'USER-SECRET', 'source': name}))
    (profiles / 'voices.json').write_text(json.dumps({
        'default_prompt_dir': 'guides', 'solo': 'second.wav',
        'voices': {
            'lead': {'prompt': 'lead.wav', 'prompt_meta': ' timing.json ', 'meta': 'ignored.json',
                     'depends': ['timing.json']},
            'alias': {'prompt': 'lead.wav', 'meta': 'alias.meta'},
            'fallback': {'prompt_wav': 'lead.wav', 'prompt_meta': ' ', 'meta': 'fallback.json'},
            'cached': {'prompt': 'lead.wav', 'meta': '../.cache/timing.json'},
        }}))
    desk = root / '.muzdesk'
    (desk / 'approvals/mix.json').write_text('{"approved": true, "comment": "USER-SECRET"}')
    (desk / 'requests/outboard.state.json').write_text('{"format":"opaque"}')
    (desk / f'requests/other/{REQUEST}.toml').write_text(
        f'ulid = "{REQUEST}"\nbase_revision = 7\nprompt = "Not the canonical request"\n')
    (desk / f'changes/{LOST}.toml').write_text(f'ulid = "{LOST}"\nsummary = "No base"\n')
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
acknowledged_shared_buses = ["air"]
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
    with (desk / f'changes/{CHANGE}.toml').open('a') as change:
        change.write(f'''[[mutations]]
[mutations.Score]
part_id = "reed_line"
mode = "AssetAudioTake"
asset_rel_path = "takes/voice.wav"
asset_sha256 = "{hashlib.sha256((root / 'takes/voice.wav').read_bytes()).hexdigest()}"
[mutations.Score.span]
start = 12
end = 64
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
    env['MZ_VOCAL_CACHE_DIR'] = '  ~/old/old phrases  '
    settings = temp / 'config/mz/plugins.json'
    settings.parent.mkdir(parents=True)
    settings.write_text('{"external":{"path":"../absent.clap","extra_args":["USER-SECRET"]}}')
    override = temp / 'override.json'
    override.write_text('{"default_backend":"builtin"}')
    env['MZ_VOCAL_CONFIG'] = '  ~/override.json  '
    voices = settings.with_name('voices.json')
    voices.write_text(json.dumps({'default_prompt_dir': 'guides', 'voices': {'extra': {
        'prompt_wav': 'fallback.wav', 'meta': 'external.json', 'prompt_text': 'USER-SECRET'}}}))
    vocals = settings.with_name('vocals.json')
    vocals.write_text(json.dumps({'default_prompt_dir': 'guides', 'voices': {'second': {
        'prompt': 'other.wav', 'prompt_meta': 'side.json'}}}))
    (settings.parent / 'guides').mkdir()
    for name in ('guides/external.json', 'guides/other.wav', 'side.json'):
        (settings.parent / name).write_bytes(b'USER-SECRET')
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
    check_legacy_fences(temp, cli)
    assert inventory(old) == before and not new.exists() and plan['plan'] and not plan['verified']
    check_evidence(plan, old)
    check_archive(plan, old)
    assert any(l['reference'] == '../../shared.mz' and l['status'] == 'external' for l in plan['links'])
    assert any(l['reference'] == 'missing.mz' and l['status'] == 'missing' for l in plan['links'])
    assert any(l['reference'] == LOST and l['status'] == 'missing' for l in plan['links'])
    assert any(l['reference'] == str(settings) and l['kind'] == 'configuration' for l in plan['links'])
    configs = [row['reference'] for row in plan['links'] if row['kind'] == 'configuration']
    for config in (override, voices, vocals):
        assert configs.count(str(config)) == 1
    for config, prompt, meta in ((voices, 'fallback.wav', 'guides/external.json'),
                                 (vocals, 'guides/other.wav', 'side.json')):
        for kind, path in (('prompt_wav', prompt), ('prompt_meta', meta)):
            row, = [l for l in plan['links'] if l['kind'] == kind and l['source'] == str(config)]
            assert row['status'] == 'external' and row['resolved'] == str(settings.parent / path)
            assert not any(write.endswith(path) for write in plan['writes'])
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
    check_archive(copy, old, new)
    assert not list(new.rglob('fallback.wav')) and not list(new.rglob('override.json'))
    assert inventory(settings.parent) == external
    assert not any((new / name).exists() for name in ('.muzdesk', '.cache', '.muz-freeze', 'vault', 'old phrases',
                                                      'desk.toml', 'plugins.json', 'vocals.json'))
    assert (new / 'patch.bin').read_bytes() == (old / 'patch.bin').read_bytes()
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
    attachment, = [link for link in copy['links'] if link['kind'] == 'decision audio' and link['candidate'] == 'A']
    assert attachment['status'] == 'review' and attachment['reference'] == '.muzdesk/review/A.wav'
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
                                         'track keys = keys -> synth.studio() -> master @ -6dB\n')

        def mz(*args):
            return subprocess.run([reference, *args], cwd=source, env=env, capture_output=True,
                                  text=True, check=True, timeout=15).stdout

        mz('render', 'piece.mz', '--no-daemon', '--fresh', '--receipt', '-o', 'take.wav')
        mz('render', 'piece.mz', '--no-daemon', '--fresh', '--receipt', '--bit-depth', '16', '-o', 'other.wav')
        mz('stage', 'piece.mz', '--node', 'keys', '--param', 'gain_db', '--from=-6', '--to=-7', '--summary', 'Tuck keys')
        note = json.loads(mz('note', '--add', 'Review the attack\nand release.', '--json'))
        request = json.loads(mz('request', '--prompt', 'Which format?', '--candidate', 'one:Float:./take.wav',
                                '--candidate', f'two:Integer:{source / "other.wav"}', '--json'))
        answer = json.loads(mz('request', '--answer', request['ulid'], '--pick', 'two',
                               '--comment', 'Migration test fixture', '--json'))
        proof = json.loads((source / 'take.wav.receipt.json').read_bytes())
        assert proof['file_sha256'] == hashlib.sha256((source / 'take.wav').read_bytes()).hexdigest()
        original = inventory(source)
        proposal = cli('migrate', source, '--plan')
        assert not proposal['verified'] and not destination.exists() and inventory(source) == original
        check_receipt(proposal, source, 'take.wav', 'SHA-256 matched')
        migrated = cli('migrate', source, '--into', destination)
        assert migrated['verified'] and migrated['writes'] == proposal['writes']
        for wav in ('take.wav', 'other.wav'):
            check_receipt(migrated, source, wav, 'SHA-256 matched', destination)
        for row in migrated['files']:
            if row['path'].startswith('.muzdesk/'):
                data = (source / row['path']).read_bytes()
                assert row['sha256'] == hashlib.sha256(data).hexdigest() and (destination / row['write']).read_bytes() == data
        imported = cli('request', destination, '--no-daemon')
        decision, = imported['requests']
        vote, = imported['answers']
        assert decision['ulid'] == request['ulid'] and decision['unverified']
        assert [c['audio_path'] for c in decision['candidates']] == ['take.wav', 'other.wav']
        assert vote['ulid'] == answer['ulid'] and vote['request_ulid'] == decision['ulid']
        assert vote['chosen_candidate_id'] == 'two' and vote['comment'] == answer['comment']
        imported_note, = cli('note', destination, '--no-daemon')
        assert imported_note['ulid'] == note['ulid'] and imported_note['body'] == note['body']
        edits = cli('changes', 'list', destination, '--all', '--no-daemon')
        edit, = edits['legacy']
        assert not edits['changes'] and edit['base_check'] == 'matched' and edit['controls'] == ['keys.gain_db']
        assert 'unverified' in edit['review'] and any(v.startswith('keys.gain_db (') for v in edit['reviewed_impact'])
        cli('eval', destination, '--change', edit['id'], reject=True)
        assert json.loads(mz('request', '--json')) == {'requests': [request], 'answers': [answer]}
        assert inventory(source) == original and not list(temp.glob('.bmz-migrate-*'))
        print('Rust project: paired recordings, decision, note and inactive edit reopened; original unchanged')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('--reference', type=Path, help='create and reopen a temporary project with the original Rust mz')
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix='bmz-migrate-') as directory:
        qualify(Path(directory), args.binary.resolve(strict=True), args.reference.resolve(strict=True) if args.reference else None)
    print('Migration passed: original intact, evidence reopened, isolated publication and rollback verified')
