#!/usr/bin/env python3
"""H3–5 qualification. The --worker mode is an offline formant phoneme renderer."""

import argparse
import array
import hashlib
import json
import math
import os
from pathlib import Path
import runpy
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
    assert req['resolved_profiles']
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
    if mode == 'mixed' and (root / 'fail-99').exists() and any(p['seed'] == 99 for p in req['phrases']):
        print(json.dumps(dict(protocol=3, ok=False, error='refused requested performance')))
        return
    if mode == 'advisory':
        print('{"log":"loading"}')
        print(json.dumps(dict(protocol=3, phrase_done='not-pending')))
        print(json.dumps(dict(protocol=2, phrase_done=req['phrases'][-1]['id'])))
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
    phrases = req['phrases'][:1] if mode in ('single', 'partial') else req['phrases']
    for phrase in phrases:
        key = phrase['id']
        assert phrase['pad_lead_s'] == .3 and phrase['pad_tail_s'] == .35
        alignments[key] = sing(phrase)
        if mode == 'bad-alignment':
            alignments[key]['notes'][0]['phones'] = ['private lyrics']
        if mode == 'bad-owner':
            alignments[key]['notes'][1]['syllables'][0] = 42
        if mode == 'bad-wave':
            Path(phrase['output_path']).write_bytes(b'RIFF')
        print(json.dumps(dict(protocol=3, phrase_done=key)), flush=True)
        if mode == 'advisory':
            print(json.dumps(dict(protocol=3, phrase_done=key)), flush=True)
        if mode == 'interrupted' or (mode == 'partial' and len(req['phrases']) == 1):
            return
        if mode == 'late':
            time.sleep(30)
    final = dict(ok=True, protocol=3, alignments=alignments)
    if mode == 'single':
        final['audio_path'] = phrases[0]['output_path']
    else:
        final['rendered'] = list(alignments)
    if mode == 'audio-only':
        del final['alignments']
    if mode == 'wrong':
        final['protocol'] = 2
    if mode == 'rejected':
        final['ok'] = False
    print(json.dumps(final), flush=True)
    if mode == 'advisory':
        # Logs after the final response are not a second protocol message.
        print('{"log":"closing"}', flush=True)
        (root / 'released').write_text('done')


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


TWO_VOICES = '''piece pins
meter 4/4
tempo 120bpm
form verse:1 refrain:1
tail 0s
part lead in verse : Vocal("alto") {
  score { | c4:h r:h | }
  lyrics "see"
  with { seed: 99 }
}
part lead in refrain : Vocal("tenor") {
  score { | d4:h r:h | }
  lyrics "now"
  with { seed: 77 }
}
track voice = lead -> vocal.synth() -> master
'''


def adapter_cases(script, root, env):
    """Exercise the packaged wire adapter without importing Torch or touching a model."""
    home = root / 'adapter'
    home.mkdir()
    legacy = home / 'rust-cache'
    legacy.mkdir()
    settings = env | {'BMZ_PIECE_ROOT': str(home), 'MZ_VOCAL_CACHE_DIR': str(legacy),
                      'XDG_CONFIG_HOME': str(home / 'config'), 'XDG_CACHE_HOME': str(home / 'cache')}

    def send(request, ok=True):
        p = subprocess.run([sys.executable, '-S', script], input=json.dumps(request).encode(),
                           cwd=home, env=settings, capture_output=True, timeout=5)
        result = json.loads(p.stdout)
        assert result['protocol'] == 3 and result['ok'] == ok and (p.returncode == 0) == ok, (result, p.stderr)
        return result

    for version in (2, 3):
        reply = send(dict(protocol=version, phrases=[], return_alignment=True))
        assert reply['rendered'] == [] and reply['alignments'] == {}
        missing = send(dict(protocol=version, phrases=[dict(track='absent')]), ok=False)
        assert 'readable voice prompt' in missing['error']
    send(dict(protocol=4, phrases=[]), ok=False)
    send(dict(notes=[], request_digest='../escaped'), ok=False)
    reply = send(dict(request_digest='empty', sample_rate=24000, total_frames=70001, notes=[]))
    with wave.open(reply['audio_path'], 'rb') as take:
        assert take.getframerate() == 24000 and take.getnframes() == 70001
        assert not any(take.readframes(70001))
    assert not list(legacy.iterdir()) and not (home / 'escaped.wav').exists()

    prompts = home / 'config' / 'mz' / 'voices'
    prompts.mkdir(parents=True)
    (prompts / 'alto.flac').write_bytes(b'profile lookup only')
    model = home / 'cache' / 'mz' / 'vocals' / 'SoulX-Singer'
    model.mkdir(parents=True)
    original = os.environ.copy()
    try:
        os.environ.clear()
        os.environ.update(settings)
        adapter = runpy.run_path(str(script))
        assert adapter['SOULX_DIR'] == model and not list(model.iterdir())
        resolve = adapter['_resolve_phrase_prompt']
        _, prompt, text, _, _ = resolve({'voice': 'alto'}, {'protocol': 2})
        assert Path(prompt) == prompts / 'alto.flac' and text == 'ah'
        (home / 'guides').mkdir()
        wav = home / 'guides' / 'lead.wav'
        wav.write_bytes((root / 'prompt.wav').read_bytes())
        meta = wav.with_name('explicit.json')
        meta.write_text('{}')
        (home / 'voices.json').write_text(json.dumps(dict(default_prompt_dir='guides', voices={
            'alto': dict(prompt='lead.wav', text='private', meta='explicit.json', seed=17, control='melody')})))
        req = dict(voice_id='alto', sample_rate=48000, seed=0, total_frames=240000, notes=[
            dict(onset_s=0.05, release_s=0.25, pitch_midi=60, phones=['HH', 'OW1', 'L', 'D'],
                 lyric='hold', vibrato_depth_cents=20, vibrato_delay_s=0.2, take=2),
            dict(onset_s=1.0, release_s=1.2, pitch_midi=62, slur=True),
            dict(onset_s=3.0, release_s=3.5, pitch_midi=65, phones=['AE1', 'IH0'], lyric='two'),
        ])
        batch, offsets, frames = adapter['_adapt_track'](req, home, 'aligned')
        p, q = batch['phrases']
        assert offsets == [0, 129600] and frames == req['total_frames']
        assert [p['seed'], q['seed'], p['take'], q['take']] == [0, 1, 2, None]
        assert p['prompt'] == str(wav) and p['prompt_meta'] == str(meta) and p['prompt_text'] == 'private'
        assert p['control'] == 'melody' and p['notes'][0]['expr']['vibrato']['delay_ms'] == 200.0
        assert math.isclose(q['notes'][0]['start_s'], .3)
        valid = {'en_' + ph for ph in ('HH', 'OW1', 'L', 'D', 'AE1', 'IH0')}
        for phrase, owners in ((p, [[0, 0], [0, 0, 0]]), (q, [[0, 1]])):
            notes = phrase['notes']
            phones = adapter['resolve_phrase_phonemes'](notes, valid)
            entries = adapter['layout_phrase'](notes, phones, phrase['duration_s'])
            rows = adapter['aligned_notes'](notes, entries, set())
            assert [row['syllables'] for row in rows] == owners
            if phrase is p:
                assert rows[1]['phones'] == ['OW1', 'L', 'D'] and rows[1]['selection'] == 'slur'
            sing(phrase)
        if adapter['np'] is not None:
            target = home / 'stitched.wav'
            adapter['_stitch'](batch, offsets, frames, target)
            samples, rate = adapter['_read_wav'](str(target))
            assert len(samples) == frames and rate == 48000
            assert samples[3000:8000].any() and not samples[96000:120000].any() and samples[150000:160000].any()
        # A named voice may not inherit the flattened first request or
        # consult the current project after its profile has been resolved.
        (home / 'voices.json').write_text('{')
        _, other, text, meta, _ = resolve(dict(track='other', prompt=prompt, options={}),
                                          dict(resolved_profiles=True, voice_id='alto',
                                               prompt_wav=str(wav), prompt_text='private'))
        assert other == prompt and text == 'ah' and meta is None
    finally:
        os.environ.clear()
        os.environ.update(original)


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

    def configure(mode='batch', *, backend_pin=True, voices=None):
        backend = {'command': [sys.executable, str(script), '--worker', mode]}
        if backend_pin:
            backend['fingerprint_paths'] = ['weights']
        if mode == 'late':
            backend['timeout_ms'] = 700
        config.write_text(json.dumps(dict(default_backend='offline', backends={'offline': backend})))
        profiles.write_text(json.dumps(dict(voices=voices or {'alto': profile})))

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

    def progress(result):
        return [int(line.split()[1]) for line in result.stderr.splitlines() if line.startswith(b'BMZ_SINGER_PROGRESS ')]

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
    result = run('render', '--allow-vocal-fallback', '-o', root / 'bad-config.wav', ok=False)
    assert b'invalid singer configuration' in result.stderr and not (root / 'bad-config.wav').exists()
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
    result = run('render', '--allow-vocal-fallback', '-o', root / 'bad-setup.wav', ok=False)
    assert b'unavailable' in result.stderr and not calls.exists() and not (root / 'bad-setup.wav').exists()
    for dep in (prompt, root / 'dictionary'):
        dep.with_suffix('.absent').rename(dep)
    cold = run('vocals', '--json', '--warm', '--track', 'voice')
    first = json.loads(cold.stdout)['tracks'][0]
    assert progress(cold) == [66, 100], cold.stderr
    assert not (root / 'vocals').exists() and first['hits'] == 0
    assert first['phrases'] == first['aligned'] == first['progress'] == 3 and first['stored'] == 2, first
    assert first['realization'] == 'external' and first['key'] != built['key']
    batch, = requests()
    assert batch['voice_id'] == 'alto' and batch['seed'] == 41 and batch['notes'][0]['take'] == 2
    assert batch['notes'][0]['phones'][-1] == 'OW1' and batch['notes'][1]['phones'][-1] == 'D'
    assert batch['phrases'][0]['notes'][1]['slur'] and batch['phrases'][0]['notes'][1]['phonemes'].endswith('-D')
    assert batch['prompt_wav'] == str(prompt) and batch['prompt_text'] == 'quiet passage'
    assert len(records()) == 2
    take = invoke('--track', 'voice', '--out-dir', root / 'takes')
    assert take['hits'] == 3 and take['key'] == first['key'] and len(requests()) == 1
    hot = run('vocals', '--warm', '--json')
    assert progress(hot) == [100] and json.loads(hot.stdout)['tracks'][0]['aligned'] == 3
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
    configure('audio-only')
    cold = invoke('--warm')
    hit = invoke('--warm')
    assert cold['aligned'] == hit['aligned'] == cold['hits'] == 0
    assert cold['key'] == hit['key'] and hit['hits'] == 3
    configure('advisory')
    noisy = run('vocals', '--json', '--warm')
    assert progress(noisy) == [66, 100] and (root / 'released').exists()
    configure('partial')
    before = records()
    failed = invoke('--warm', ok=False)
    assert progress(failed) == [66] and len(records() - before) == 1
    assert len(requests()[-1]['phrases']) == 1
    again = invoke('--warm', ok=False)
    assert progress(again) == [66] and len(requests()[-1]['phrases']) == 1
    for mode in ('interrupted', 'rejected', 'wrong', 'dead', 'bad-wave', 'malformed', 'bad-alignment', 'bad-owner', 'late'):
        configure(mode)
        before = records()
        result = invoke('--warm', ok=False)
        assert records() == before, mode
        assert 100 not in progress(result), mode
        assert not Path(requests()[-1]['phrases'][0]['output_path']).parent.exists()
        assert result.returncode == 4 and 'E0522' in json.loads(result.stdout)['error']['message'], result.stdout
        if mode == 'late':
            assert b'timed out' in result.stdout
        if mode == 'interrupted':
            assert progress(result) == [66]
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
    # These controls share Rust's breath digest ("423"), but the independent
    # seed changes the noise. A failed worker must not recover the old take.
    original = path.read_text()
    path.write_text(original.replace('seed = 41', 'steps = 4, seed = 23'))
    native_backend = {'BMZ_VOCAL_BACKEND': 'builtin'}
    run('render', '-o', root / 'seed-23.wav', extra=native_backend)
    assert invoke('--warm', extra=native_backend)['hits'] == 1
    path.write_text(original.replace('seed = 41', 'steps = 42, seed = 3'))
    missing = {'BMZ_VOCAL_BACKEND': str(root / 'missing-singer')}
    run('render', '--allow-vocal-fallback', '-o', root / 'spawn.wav', extra=missing)
    run('render', '--fresh-vocals', '-o', root / 'native.wav', extra=native_backend)
    recovered = (root / 'spawn.wav').read_bytes()
    assert recovered == (root / 'native.wav').read_bytes() and recovered != (root / 'seed-23.wav').read_bytes()
    path.write_text(original)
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
    legacy = root / 'legacy'
    legacy.mkdir()
    (legacy / 'sentinel').write_bytes(b'old store')
    prompts = root / 'guides'
    prompts.mkdir()
    (prompts / 'alto.wav').write_bytes(prompt.read_bytes())
    sidecar = prompts / 'alto.meta.json'
    sidecar.write_text('a')
    legacy_env = {'MZ_VOCAL_CACHE_DIR': str(legacy), 'MZ_VOCAL_CACHE_MAX_BYTES': '0',
                  'MZ_VOCAL_PROMPTS_DIR': str(prompts)}
    configure()
    profiles.write_text('{}')
    cold = invoke('--warm', extra=legacy_env)
    assert cold['hits'] == 0 and requests()[-1]['prompt_wav'] == str(prompts / 'alto.wav')
    assert requests()[-1]['phrases'][0]['prompt_meta'] == str(sidecar)
    assert invoke('--warm', extra=legacy_env)['hits'] == 3
    sidecar.write_text('b')
    assert invoke('--warm', extra=legacy_env)['hits'] == 0
    assert list(legacy.iterdir()) == [legacy / 'sentinel'] and (legacy / 'sentinel').read_bytes() == b'old store'
    native = root / 'native-cache'
    dual = legacy_env | {'BMZ_VOCAL_CACHE_DIR': str(native)}
    assert invoke('--warm', extra=dual)['stored'] == 2 and list(native.rglob('*.sung'))
    assert list(legacy.iterdir()) == [legacy / 'sentinel']
    # A profile-local dependency and the score-local dictionary are both
    # required, and changing either invalidates the same request.
    guide = root / 'phonetic rules'
    guide.write_bytes(b'A')
    profile['depends'] = [guide.name]
    configure()
    assert invoke('--warm')['hits'] == 0
    assert requests()[-1]['depends'] == [str(guide), str(root / 'dictionary')]
    guide.write_bytes(b'B')
    assert invoke('--warm')['hits'] == 0
    guide.unlink()
    n = len(requests())
    run('render', '--allow-vocal-fallback', '-o', root / 'missing-rules.wav', ok=False)
    assert len(requests()) == n and not (root / 'missing-rules.wav').exists()
    del profile['depends']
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
    assert all(g['model_pin'] == 'declared_inputs' for g in groups)
    assert [(p['digest'], p['worker']['control']) for g in groups for p in g['phrases']] == [
        (p['id'], p['control']) for p in jobs]
    for key, value in [('cfg', 4.25), ('steps', 50), ('control_mode', 'score')]:
        path.write_text(OVERRIDES.replace('seed: 77', f'seed: 77, {key}: {json.dumps(value)}'))
        changed = invoke('--warm')
        assert changed['hits'] == 2 and changed['stored'] == 1 and changed['aligned'] == 3
        job, = requests()[-1]['phrases']
        assert job['seed'] == 77 and job['id'] != jobs[0]['id']
        assert job['control' if key == 'control_mode' else key] == value
    # Only the failed request changes: first group warm, middle rejected,
    # final cold. Verify receipt attribution as well as actual mixed PCM.
    path.write_text(OVERRIDES)
    configure('mixed')
    run('render', '-o', root / 'all-external.wav')
    jobs = requests()[-1]['phrases']
    assert [p['seed'] for p in jobs] == [77, 99, 11]
    for job in jobs[1:]:
        entry, = [p for p in records() if p.stem == job['id']]
        entry.unlink()
    (root / 'fail-99').touch()
    n = len(requests())
    result = run('render', '--allow-vocal-fallback', '--receipt', '-o', root / 'mixed.wav')
    assert b'W0364' in result.stderr and [[p['seed'] for p in job['phrases']] for job in requests()[n:]] == [[99], [11]]
    receipt = json.loads((root / 'mixed.wav.receipt.json').read_bytes())
    decision, = receipt['cache']['vocals']
    assert decision['realization'] == 'mixed' and decision['aligned'] == 2 and decision['hits'] == 1, decision
    voice, = [item for item in receipt['external_inputs'] if item['kind'] == 'vocal_audio']
    assert voice['fallback'] and voice['realization'] == 'mixed' and voice['coverage'] == 'declared_inputs', voice
    assert receipt['fallback'] and receipt['input_coverage'] == 'declared_inputs'
    before = (root / 'all-external.wav').read_bytes()[56:]
    after = (root / 'mixed.wav').read_bytes()[56:]
    for i in range(3):
        passage = slice((i * 2 * 48000 + 1200) * 8, (i * 2 * 48000 + 40000) * 8)
        assert any(after[passage]) and (before[passage] == after[passage]) == (i != 1)
    report = run('check', '--audio', '--json', '--allow-vocal-fallback')
    assert any(r['gate_id'] == 'render.vocal_fallback' and r['severity'] == 'Warn' for r in json.loads(report.stdout))
    failed = invoke('--warm', ok=False)
    assert b'refused requested performance' in failed.stdout and progress(failed) == [66]
    # With no global model pin, only one of the two voice profiles declares
    # a dependency. Reject alto, then retry it with the tenor still cached.
    path.write_text(TWO_VOICES)
    for pinned in ('alto', 'tenor'):
        voices = {'alto': profile, 'tenor': profile}
        voices[pinned] = profile | {'depends': ['dictionary']}
        configure('mixed', backend_pin=False, voices=voices)
        singer, = json.loads(run('check', '--inventory', '--json').stdout)['vocals']
        assert singer['model_pin'] == 'unpinned'
        assert [g['model_pin'] for g in singer['groups']] == [
            'declared_inputs' if name == pinned else 'unpinned' for name in voices]
        for fallback in (True, False):
            if fallback:
                (root / 'fail-99').touch()
            else:
                (root / 'fail-99').unlink()
            flags = ['--allow-vocal-fallback'] if fallback else []
            out = root / f'pin-{pinned}-{fallback}.wav'
            result = run('render', '--receipt', *flags, '-o', out)
            receipt = json.loads(Path(f'{out}.receipt.json').read_bytes())
            voice, = [item for item in receipt['external_inputs'] if item['kind'] == 'vocal_audio']
            unpinned = not fallback or pinned == 'alto'
            assert voice['realization'] == ('mixed' if fallback else 'external') and voice['fallback'] == fallback
            assert voice['coverage'] == receipt['input_coverage'] == ('unpinned' if unpinned else 'declared_inputs')
            assert (b'unpinned model' in result.stderr) == unpinned
            assert ('unpinned_input' in receipt['review_reasons']) == unpinned and not receipt['reviewable']
            if not fallback:
                assert receipt['cache']['vocals'][0]['hits'] == 1
    adapter_cases(binary.with_name('soulx_singer.py'), root, env)
    print('H3–5: timed v2/v3 and track requests, profiles, cache identity, alignment, interruptions, mixed fallback and serialization passed')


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
