#!/usr/bin/env python3
"""H3–5 qualification. The --worker mode is an offline formant phoneme renderer."""

import argparse
import array
import hashlib
import json
import math
import os
from pathlib import Path
import select
import struct
import subprocess
import sys
import tempfile
import time
import wave


RATE = 24000
VOWELS = {'AA': (770, 1230), 'AH': (700, 1220), 'AE': (660, 1720), 'EH': (530, 1840),
          'IH': (390, 1990), 'IY': (270, 2290), 'OW': (490, 910), 'UW': (300, 870)}


def phonemes(note):
    if note.get('phonemes'):
        return note['phonemes'].split('-'), 'override'
    if note['slur']:
        return ['AH1'], 'slur'
    return {'hold': ['HH', 'OW1', 'L', 'D'], 'see': ['S', 'IY1'], 'sun': ['S', 'AH1', 'N'],
            'now': ['N', 'AW1']}.get(note['lyric'].lower(), ['AA1']), 'g2p'


def sing(phrase):
    """Add harmonic glottal pulses with two resonances and fricated consonants."""
    samples = array.array('h', [0]) * round(phrase['duration_s'] * RATE)
    rows, owner = [], -1
    state = ((phrase.get('seed') or 0) + (phrase.get('take') or 0) * 100003 + 1) & 0xffffffff
    for i, note in enumerate(phrase['notes']):
        phones, selection = phonemes(note)
        first = round(note['start_s'] * RATE)
        end = min(len(samples), round(note['end_s'] * RATE))
        vowel = next((p[:2] for p in phones if p[:2] in VOWELS), 'AA')
        f1, f2 = VOWELS[vowel]
        freq = 440 * 2 ** ((note['pitch'] - 69) / 12)
        components = [(h * freq * math.tau / RATE,
                       (0.28 / h + math.exp(-((h * freq - f1) / 125) ** 2)
                        + 0.5 * math.exp(-((h * freq - f2) / 185) ** 2)))
                      for h in range(1, 1 + min(32, int(5000 / freq)))]
        for j in range(end - first):
            opening = min(1, j / 200, (end - first - j) / 300)
            tone = sum(a * math.sin(w * j) for w, a in components)
            if phones[0] in ('S', 'HH', 'F') and j < 800:
                state = (state * 1664525 + 1013904223) & 0xffffffff
                tone = tone * j / 800 + (state / 2147483648 - 1) * (1 - j / 800)
            samples[first + j] = max(-32767, min(32767, round(6000 * note['velocity'] * opening * tone)))
        if not note['slur'] or owner < 0:
            owner += 1
        rows.append(dict(note=i, start_us=round(first / RATE * 1e6), end_us=round(end / RATE * 1e6),
                         phones=phones, syllables=[owner] * len(phones), selection=selection, default_vowel=False))
    with wave.open(phrase['output_path'], 'wb') as out:
        out.setparams((1, 2, RATE, 0, 'NONE', 'not compressed'))
        out.writeframes(samples.tobytes())
    return dict(model_sha256=hashlib.sha256(b'bmz-offline-phones-1').hexdigest(), prompt_sha256=None,
                control=phrase['control'] or 'score', fallback=None, notes=rows)


def worker(mode):
    req = json.load(sys.stdin)
    root = Path(os.environ['BMZ_PIECE_ROOT'])
    if os.environ.get('BMZ_VERIFY_SINGING') == '1':
        assert os.environ['MZ_PIECE_ROOT'] == str(root)
        assert os.environ['MZ_VOCAL_CONFIG'] == os.environ['BMZ_VOCAL_CONFIG'] == str(root / 'vocals.json')
        assert os.environ['MZ_VOCAL_CACHE_DIR'] == os.environ['BMZ_VOCAL_CACHE_DIR']
    assert req['sample_rate'] == 48000 and req['protocol'] == 3 and req['return_alignment']
    assert req['request_digest'] == req['phrases'][0]['id']
    assert req['notes'][0]['onset_s'] == req['phrases'][0]['notes'][0]['start_s'] == 0.3
    assert req['notes'][0]['phones'] and req['total_frames'] > 0
    first = req['phrases'][0]
    assert req['control_mode'] == first['control']
    assert all(req[key] == first[key] for key in ('cfg', 'steps', 'seed', 'prompt_text'))
    with (root / 'calls').open('a') as log:
        log.write(json.dumps(req) + '\n')
    if mode == 'malformed':
        print('{not JSON')
        return
    if mode == 'dead':
        os._exit(9)
    if mode == 'serial':
        with (root / 'worker.busy').open('x'):
            time.sleep(.07)
        (root / 'worker.busy').unlink()
    if mode == 'cancel':
        # Exercise the job's parent-death path with a worker grandchild. Both
        # must be gone before another operator can start a GPU inference.
        child = os.fork()
        if child:
            (root / 'processes').write_text(f'{os.getpid()} {child}')
            print(json.dumps(dict(protocol=3, phrase_done=req['phrases'][0]['id'])), flush=True)
        time.sleep(30)
        return
    alignments = {}
    phrases = req['phrases'][:1] if mode == 'single' else req['phrases']
    for phrase in phrases:
        key = phrase['id']
        assert phrase['pad_lead_s'] == .3 and phrase['pad_tail_s'] == .35
        alignments[key] = sing(phrase)
        if mode == 'bad-alignment':
            alignments[key]['notes'][0]['phones'] = ['private lyrics']
        if mode == 'bad-wave':
            Path(phrase['output_path']).write_bytes(b'RIFF')
        print(json.dumps(dict(protocol=3, phrase_done=key)), flush=True)
        if mode == 'interrupted':
            return
        if mode == 'late':
            time.sleep(30)
    final = dict(ok=True, protocol=3, alignments=alignments)
    if mode == 'single':
        final['audio_path'] = phrases[0]['output_path']
    else:
        final['rendered'] = list(alignments)
    if mode == 'wrong':
        final['protocol'] = 2
    if mode == 'rejected':
        final['ok'] = False
    print(json.dumps(final), flush=True)


SCORE = '''piece singing
meter 4/4
tempo 120bpm
form verse:3
tail 0s
part lead in verse : Vocal(voice = "alto", mode = Melody) {
  score { | c4:q d4:q r:h | c4:q d4:q r:h | e4:q g4:q r:h | }
  lyrics "hold1 ~ | hold1 ~ | see now"
}
track voice = lead -> vocal.synth(take = 2, seed = 41, depends = ["dictionary"]) -> master
'''


OVERRIDES = '''piece settings
meter 4/4
tempo 120bpm
form verse:3
tail 0s
part lead with { seed: 5, prompt_text: "private guide" }
part lead in verse : Vocal(voice = "alto", mode = Melody) {
  score { | c4:h r:h | c4:h r:h | c4:h r:h | }
  lyrics "see see see"
  with { cfg: 3.9, steps: 45, control_mode: "melody", seed: 11 }
}
override verse / lead [bars 1..2] {
  score { | c4:h r:h | }
  lyrics "see"
  with { seed: 77 }
}
override verse / lead [bars 2..3] {
  score { | c4:h r:h | }
  lyrics "see"
  with { seed: 99, control_mode: "score" }
}
track voice = lead -> vocal.synth(cfg = 2, steps = 10) -> master
'''


def qualify(binary, root):
    env = {'PATH': os.defpath, 'LC_ALL': 'C.UTF-8', 'PYTHONDONTWRITEBYTECODE': '1', 'BMZ_VERIFY_SINGING': '1'}
    for name in ('HOME', 'XDG_CONFIG_HOME', 'XDG_CACHE_HOME', 'XDG_RUNTIME_DIR'):
        directory = root / name
        directory.mkdir(mode=0o700)
        env[name] = str(directory)
    path = root / 'song.mz'
    path.write_text(SCORE)
    (root / 'dictionary').write_bytes(b'A')
    (root / 'weights').mkdir()
    model = root / 'weights' / 'version'
    model.write_bytes(b'1')
    prompt = root / 'prompt.wav'
    with wave.open(str(prompt), 'wb') as w:
        w.setparams((1, 2, RATE, 0, 'NONE', 'not compressed'))
        w.writeframes(struct.pack('<hh', 100, -100) * 240)
    profile = {'prompt_wav': 'prompt.wav', 'prompt_text': 'quiet passage', 'vel_contour_db': 1.0}
    config = root / 'vocals.json'
    calls = root / 'calls'
    script = Path('workers and voices/processor.py')
    (root / script.parent).mkdir()
    (root / script).write_bytes(Path(__file__).read_bytes())
    profiles = root / 'voices.json'

    def configure(mode='batch'):
        backend = {'command': [sys.executable, str(script), '--worker', mode], 'fingerprint_paths': ['weights']}
        if mode == 'late':
            backend['timeout_ms'] = 700
        config.write_text(json.dumps(dict(default_backend='offline', backends={'offline': backend})))
        profiles.write_text(json.dumps(dict(voices={'alto': profile})))

    def run(cmd, *flags, ok=True, extra=None):
        p = subprocess.run([binary, cmd, path, *flags, '--no-daemon'], env=env | (extra or {}),
                           cwd=root, capture_output=True, timeout=12)
        assert (p.returncode == 0) == ok, (cmd, flags, p.returncode, p.stderr[:1000], p.stdout[:300])
        return p

    def invoke(*args, **kwargs):
        p = run('vocals', '--json', *args, **kwargs)
        return json.loads(p.stdout)['tracks'][0] if not p.returncode else p

    def requests():
        return [json.loads(line) for line in calls.read_text().splitlines()] if calls.exists() else []

    def records():
        return set(root.glob('XDG_CACHE_HOME/bmz/vocals/*/phrases/*.sung'))

    plain = invoke('--warm')
    assert plain['realization'] == 'formant' and 'W0363' in plain['disclosure']
    assert 'no singer configured' in plain['disclosure'] and not calls.exists()
    # A malformed backend fails only when selected. Neither a direct
    # backend nor the project's valid profile/command consults it.
    xdg = root / 'XDG_CONFIG_HOME' / 'bmz'
    xdg.mkdir(exist_ok=True)
    (xdg / 'vocals.json').write_text('{')
    (xdg / 'voices.json').write_text('[]')
    assert b'invalid singer configuration' in invoke('--warm', ok=False).stdout
    assert invoke('--warm', extra={'BMZ_VOCAL_BACKEND': 'builtin'})['realization'] == 'formant'
    configure()
    inventory = run('check', '--inventory', '--json').stdout
    assert b'quiet passage' not in inventory and b'hold1' not in inventory and bytes(root) not in inventory
    assert b'worker' in inventory and not calls.exists()
    run('check')
    assert not calls.exists()
    path.write_text(SCORE + 'track echo = lead -> vocal.synth() -> master\n')
    assert b'--track' in invoke('--warm', ok=False).stdout and not calls.exists()
    path.write_text(SCORE)
    built = invoke('--warm', '--backend', 'builtin')
    assert built['realization'] == 'formant' and not records() and not calls.exists()
    # A formant take uses the prompt name in its seed but no worker assets.
    # A missing prompt and dictionary must still block the external worker.
    for dep in (prompt, root / 'dictionary'):
        dep.rename(dep.with_suffix('.absent'))
    builtin = invoke('--warm', '--fresh', '--backend', 'builtin')
    assert builtin['key'] == built['key'] and builtin['realization'] == 'formant'
    assert b'unavailable' in invoke('--warm', ok=False).stdout and not calls.exists()
    for dep in (prompt, root / 'dictionary'):
        dep.with_suffix('.absent').rename(dep)
    first = invoke('--warm', '--track', 'voice')
    assert not (root / 'vocals').exists() and first['hits'] == 0
    assert first['phrases'] == first['aligned'] == 3 and first['stored'] == first['progress'] == 2, first
    assert first['realization'] == 'external' and first['key'] != built['key']
    batch, = requests()
    assert batch['voice_id'] == 'alto' and batch['seed'] == 41 and batch['notes'][0]['take'] == 2
    assert batch['notes'][0]['phones'][-1] == 'OW1' and batch['notes'][1]['phones'][-1] == 'D'
    assert batch['phrases'][0]['notes'][1]['slur'] and batch['phrases'][0]['notes'][1]['phonemes'].endswith('-D')
    assert batch['prompt_wav'] == str(prompt) and batch['prompt_text'] == 'quiet passage'
    assert len(records()) == 2
    take = invoke('--track', 'voice', '--out-dir', root / 'takes')
    assert take['hits'] == 3 and take['key'] == first['key'] and len(requests()) == 1
    raw = (root / 'takes' / 'voice.wav').read_bytes()
    assert struct.unpack_from('<I', raw, 24)[0] == 48000 and len(raw) == 56 + 6 * 48000 * 8
    assert any(raw[56:56 + 48000 * 8]) and raw[56:56 + 48000 * 8] == raw[56 + 96000 * 8:56 + 144000 * 8]
    run('render', '-o', root / 'hit.wav')
    assert len(requests()) == 1
    dry = {'BMZ_VOCAL_CACHE_MAX_BYTES': '0'}
    assert b'cache' in invoke('--warm', '--fresh', extra=dry, ok=False).stdout
    assert invoke('--fresh', '--out-dir', root / 'uncached', extra=dry)['stored'] == 0
    assert (root / 'uncached' / 'lead.wav').stat().st_size == len(raw)
    damaged = next(iter(records()))
    damaged.write_bytes(damaged.read_bytes()[:-1] + bytes([damaged.read_bytes()[-1] ^ 1]))
    assert invoke('--warm')['stored'] == 1 and len(requests()[-1]['phrases']) == 1
    assert invoke('--warm', '--fresh')['hits'] == 0
    for dependency in [prompt, model, root / 'dictionary']:
        data = bytearray(dependency.read_bytes())
        data[-1] ^= 1
        dependency.write_bytes(data)
        assert invoke('--warm')['hits'] == 0
    profile['vel_contour_db'] = 2.0
    configure()
    assert invoke('--warm')['hits'] == 0
    path.write_text(SCORE.replace('take = 2', 'take = 3'))
    assert invoke('--warm')['hits'] == 0
    configure('single')
    n = len(requests())
    assert invoke('--warm')['aligned'] == 3 and len(requests()) == n + 2
    for mode in ('interrupted', 'rejected', 'wrong', 'dead', 'bad-wave', 'malformed', 'bad-alignment', 'late'):
        configure(mode)
        before = records()
        result = invoke('--warm', ok=False)
        assert records() == before, mode
        assert result.returncode == 4 and 'E0522' in json.loads(result.stdout)['error']['message'], result.stdout
        if mode == 'late':
            assert b'timed out' in result.stdout
        if mode == 'interrupted':
            assert b'BMZ_SINGER_PROGRESS' in result.stderr
    configure('rejected')
    run('render', '-o', root / 'strict.wav', ok=False)
    assert not (root / 'strict.wav').exists()
    recovered = run('render', '--allow-vocal-fallback', '-o', root / 'fallback.wav')
    assert b'W0364' in recovered.stderr and b'substituted' in recovered.stderr and (root / 'fallback.wav').is_file()
    report = run('check', '--audio', '--json', '--allow-vocal-fallback')
    assert any(r['gate_id'] == 'render.vocal_fallback' and r['target'] == 'master' and r['severity'] == 'Warn'
               for r in json.loads(report.stdout))
    assert b'E0522' in invoke('--warm', ok=False).stdout
    n = len(requests())
    run('vocals', '--warm', '--allow-vocal-fallback', ok=False)
    assert len(requests()) == n
    configure('cancel')
    before = records()
    argv = [binary, 'vocals', path, '--warm', '--fresh', '--no-daemon']
    with subprocess.Popen(argv, cwd=root, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as job:
        try:
            assert select.select([job.stderr], [], [], 8)[0] and b'BMZ_SINGER_PROGRESS' in job.stderr.readline()
            pids = [os.pidfd_open(int(pid)) for pid in (root / 'processes').read_text().split()]
        finally:
            job.kill()
            job.wait(timeout=3)
        try:
            for fd in pids:
                assert select.select([fd], [], [], 3)[0], 'orphaned vocal worker'
        finally:
            for fd in pids:
                os.close(fd)
    assert records() == before
    configure('serial')
    jobs = [subprocess.Popen(argv, cwd=root, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE) for _ in range(2)]
    for proc in jobs:
        _, err = proc.communicate(timeout=12)
        assert not proc.returncode, err
    limited = {'BMZ_VOCAL_CACHE_MAX_BYTES': '950000'}
    assert invoke('--warm', '--fresh', extra=limited)['stored'] == 2
    assert sum(p.stat().st_size for p in records()) <= 950000
    assert list(root.glob('XDG_CACHE_HOME/bmz/vocals/*/formants/*.sung'))
    assert not list(root.glob('XDG_CACHE_HOME/mz/*'))
    configure()
    path.write_text(OVERRIDES)
    resolved = invoke('--warm')
    assert resolved['aligned'] == resolved['stored'] == 3
    jobs = requests()[-1]['phrases']
    assert [(p['seed'], p['control']) for p in jobs] == [(77, 'melody'), (99, 'score'), (11, 'melody')]
    assert all((p['track'], p['cfg'], p['steps'], p['prompt_text']) ==
               ('alto', 3.9, 45, 'private guide') for p in jobs)
    report = run('check', '--inventory', '--json').stdout
    assert b'private guide' not in report
    groups = json.loads(report)['vocals'][0]['groups']
    assert [(p['digest'], p['worker']['control']) for g in groups for p in g['phrases']] == [
        (p['id'], p['control']) for p in jobs]
    for key, value in [('cfg', 4.25), ('steps', 50), ('control_mode', 'score')]:
        path.write_text(OVERRIDES.replace('seed: 77', f'seed: 77, {key}: {json.dumps(value)}'))
        changed = invoke('--warm')
        assert changed['hits'] == 2 and changed['stored'] == 1 and changed['aligned'] == 3
        job, = requests()[-1]['phrases']
        assert job['seed'] == 77 and job['id'] != jobs[0]['id']
        assert job['control' if key == 'control_mode' else key] == value
    print('H3–5: timed phoneme synthesis, passive checks, identity, progress, interruptions, fallback, eviction and serialization passed')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', nargs='?', type=Path)
    parser.add_argument('--worker')
    args = parser.parse_args()
    if args.worker:
        worker(args.worker)
    elif args.binary:
        with tempfile.TemporaryDirectory(prefix='bmz-vocals-') as space:
            qualify(args.binary.resolve(), Path(space))
    else:
        parser.error('provide BMZ executable')
