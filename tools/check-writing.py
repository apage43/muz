"""Qualify writing through a detached bmz binary: python3 tools/check-writing.py build/bmz."""

from collections import Counter
import json
from math import isclose, isfinite, log
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import wave


ROOT = Path(__file__).resolve().parents[1]
PPQ = 960_000
STD = ('arrange automation checks gestures mix patterns perform physical piano selftest '
       'slicer strings synthesis vocals voicings wavetables woodwinds').split()
PACKS = 'karoryfer plugins sonatina unreal virtuosity_drums vsco2'.split()
PROJECT = Path('examples/polyrhythm_etude')
SELFTEST = Path('std/selftest.mz')
DECISION = Path('examples/decision')  # BMZ tutorial, not one of the eleven reference pieces.
# Piece name -> expected static range targets and full-mix acoustic rules.
EXAMPLES = {
    'centrifuge_band.mz': (['vocal'], ['lufs', 'true_peak', 'sub_mono_corr']),
    'chamber_miniature.mz': (['flute_trk'], ['lufs', 'true_peak', 'crest']),
    'midnight_arpeggio.mz': ([], ['lufs', 'lra', 'true_peak', 'sub_mono_corr']),
    PROJECT.name: (['flute_trk'], ['lufs', 'true_peak', 'sub_mono_corr']),
    'string_etude_01_cello_one_pitch_four_ways.mz': (['cello_trk'], ['true_peak']),
    'string_etude_02_violin_cantabile_and_shifts.mz': (['vln_trk'], ['true_peak']),
    'string_etude_03_violin_agility_strokes.mz': (['vln_trk'], ['true_peak']),
    'string_etude_04_cello_polyphony_and_pluck.mz': (['cello_trk'], ['true_peak']),
    'string_etude_05_viola_elegy_and_mute.mz': (['vla_trk'], ['true_peak']),
    'string_etude_06_contrabass_scherzo.mz': (['bass_trk'], ['true_peak']),
    'string_etude_07_quartet_and_section_divisi.mz': (
        ['q_vln1_trk', 'vln1_sec', 'cb_sec'], ['lufs', 'lra', 'true_peak']),
}
RANGES = {
    **{Path('examples', name): ranges for name, (ranges, _) in EXAMPLES.items()},
    PROJECT / 'lead.mz': ['flute_trk'], PROJECT / 'bass.mz': [],
    PROJECT / 'drums.mz': [], PROJECT / 'spine.mz': [],
    DECISION: [], DECISION / 'spine.mz': [], DECISION / 'tape_warmth.mz': [],
}


def inventory():
    expected = {Path(folder, name + '.mz') for folder, names in [('std', STD), ('packs', PACKS)]
                for name in names}
    expected.update(RANGES)
    # Include directories even when empty, and classify every part by its full
    # relative path. A new part in the tutorial needs review just like any other.
    found = set()
    for folder in ('std', 'packs', 'examples'):
        for path in (ROOT / folder).rglob('*'):
            rel = path.relative_to(ROOT)
            if path.suffix == '.mz' or (folder == 'examples' and path.is_dir()):
                assert not path.is_symlink(), ('symlink in shipped sources', rel)
                if rel in expected:
                    assert path.is_dir() == (rel in (PROJECT, DECISION)), ('unexpected target kind', rel)
                found.add(rel)
    assert found == expected, ('missing', sorted(expected - found), 'unclassified', sorted(found - expected))
    return sorted(expected)


def reject_constant(text):
    raise ValueError(f'non-JSON number: {text}')


class Cli:
    def __init__(self, binary, root):
        self.root = root
        self.exe = root / 'bmz'
        shutil.copy2(binary, self.exe)  # A symlink would still find the checkout via /proc/self/exe.
        self.env = {'LC_ALL': 'C.UTF-8', 'PATH': os.defpath}
        for key in ('HOME', 'XDG_CACHE_HOME', 'XDG_DATA_HOME', 'XDG_CONFIG_HOME',
                    'XDG_STATE_HOME', 'XDG_RUNTIME_DIR'):
            folder = root / key
            folder.mkdir(mode=0o700)
            self.env[key] = str(folder)

    def write(self, name, text):
        path = self.root / name
        path.parent.mkdir(exist_ok=True, parents=True)
        path.write_text(text, encoding='utf-8')
        return path

    def run(self, *args, status=0, stdin=b'', override=None, stdout=subprocess.PIPE, timeout=15):
        env = self.env if override is None else dict(self.env, BMZ_STD_DIR=str(override))
        p = subprocess.run([self.exe, *args], cwd=self.root, env=env, input=stdin,
                           stdout=stdout, stderr=subprocess.PIPE, timeout=timeout)
        if p.returncode != status:
            raise AssertionError((args, 'expected', status, 'got', p.returncode,
                                  (p.stdout or b'')[:1200], p.stderr[:1200]))
        if override == self.root / 'corpus':
            assert not re.search(rb'(?im)^\s*(?:warning|error)\b', p.stderr), (args, p.stderr[:500])
        return p

    def data(self, *args, **kwargs):
        p = self.run(*args, **kwargs)
        try:
            return json.loads(p.stdout.decode('utf-8'), parse_constant=reject_constant)
        except ValueError as e:
            raise AssertionError((args, 'invalid stdout JSON', p.stdout[:500], p.stderr[:500])) from e

    def evaluate(self, path, *expr, **kwargs):
        return self.data('eval', path, *expr, '--json', **kwargs)

    def check(self, path, status=0, **kwargs):
        rows = self.data('check', path, '--no-daemon', '--json', status=status, **kwargs)
        assert isinstance(rows, list), (path, rows)
        severity = {'Passed': 'Pass', 'Measured': 'Info', 'Warned': 'Warn',
                    'Unverified': 'Warn', 'Failed': 'Fail'}
        for row in rows:
            assert row['gate_id'] and isinstance(row['target'], str), (path, row)
            assert severity[row['status']] == row['severity'], (path, row)
            assert type(row['value']) in (int, float) and isfinite(row['value']), (path, row)
        assert any(r['status'] == 'Failed' for r in rows) == (status == 1), (path, rows)
        return rows

    def error(self, *args, status=3, code=None, **kwargs):
        error = self.data(*args, '--json', status=status, **kwargs)['error']
        assert error['code'] == status and error['message'], (args, error)
        if code:
            assert code in json.dumps(error), (args, code, error)


def metric(rows, name):
    matches = [r for r in rows if r['gate_id'] == name]
    assert len(matches) == 1, (name, rows)
    return matches[0]


def corpus(cli):
    targets = inventory()
    for rel in targets:
        if rel.suffix == '.mz':
            dest = cli.root / 'corpus' / rel
            dest.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(ROOT / rel, dest)
    # Collect problems across all members, including isolated parts beside the spine.
    failures = []
    for rel in targets:
        try:
            rows = cli.check(Path('corpus') / rel, override=cli.root / 'corpus')
            assert all(r['status'] in ('Passed', 'Measured') for r in rows), rows
            ranges = [r['target'] for r in rows if r['gate_id'] == 'range' and r['status'] == 'Passed']
            assert sorted(ranges) == sorted(RANGES.get(rel, [])), rows
            if rel.stem == 'centrifuge_band':
                assert metric(rows, 'prosody.max_phrase')['status'] == 'Passed'
            if rel == SELFTEST:
                checks = [r for r in rows if r['gate_id'] == 'assert']
                assert len(checks) == 46 and all(r['status'] == 'Passed' for r in checks), checks
        except (AssertionError, KeyError, TypeError, subprocess.TimeoutExpired) as e:
            failures.append(f'{rel}: {str(e)[:1500]}')
    if failures:
        raise AssertionError('Static qualification:\n' + '\n'.join(failures))
    path = Path('corpus') / SELFTEST
    checks = cli.evaluate(path)['assertions']
    lines = (cli.root / path).read_text(encoding='utf-8').splitlines()
    expected = {i: line.rsplit(', "', 1)[1][:-1] for i, line in enumerate(lines, 1)
                if line.startswith('check ')}
    assert len(checks) == len(expected) and all(c['passed'] is True for c in checks)
    assert {c['line']: c['message'] for c in checks} == expected
    assert cli.evaluate(path, 'map(_euc38, fn(n) => n.at)') == [0, 0.75, 1.5]
    assert cli.evaluate(path, 'span(_empty_bar) == 4beats && len(notes(_empty_bar)) == 0') is True
    print(f'Clean static reports: {len(targets)} targets; {len(checks)} standard-library assertions')


def tokens(cli, text):
    raw = text.encode('utf-8')
    items = cli.data('tokens', stdin=raw)
    assert isinstance(items, list)
    cursor = 0
    pairs = []
    for item in items:
        a, b = item['start'], item['end']
        assert type(a) is type(b) is int and a == cursor < b <= len(raw), item
        assert isinstance(item['kind'], str) and item['kind'], item
        pairs.append((item['kind'], raw[a:b].decode('utf-8')))
        cursor = b
    assert cursor == len(raw), (cursor, len(raw))
    return pairs


def syntax(cli):
    assert tokens(cli, '') == []
    partial = ('// étude\r\nlet F1 = 16%3 /* keep */\nlet level = 50%\n'
               'part p : Poly { score { | [c4 f#4]:q #{note(60, /* dur */ 1beats)} | [g4')
    stream = tokens(cli, partial)
    assert {('LineComment', '// étude'), ('BlockComment', '/* keep */'), ('Whitespace', ' '),
            ('Newline', '\r\n'), ('Percent', '%'), ('HashLBrace', '#{')} <= set(stream)
    assert [text for _, text in stream if '%' in text] == ['%', '50%']
    assert ('ErrorToken', '§') in tokens(cli, 'let bad = §\nlet next = "incomplete')
    for cut in ('harmony a = | Dm9 | C7(b9,', 'part kit : Drums { drums { | hat: x . o g@',
                'part vox : Vocal(mode = Melody) { lyrics "hé\nllo | next'):
        tokens(cli, cut)
    assert ('BlockComment', '/* still open') in tokens(cli, 'let x = 1 /* still open')
    cli.run('tokens', stdin=b'let x = "\xff"', status=4)

    src = ('// réponse\nlet   F1=  10%3\nlet  xs=[F1,2,3]\n'
           'fn   shifted(x, y =  /* offset */ 4)= x+y\n'
           'let words = """\n  here\n    there\n"""\n')
    probe = '[xs, shifted(3), words]'
    path = cli.write('pretty/values.mz', src)
    other = cli.write('pretty/other.mz', 'let   amount=  50% // do not erase\n')
    untouched = cli.write('pretty/notes.txt', 'let   unformatted =     1')
    before = cli.evaluate(path, probe)
    assert before == [[1, 2, 3], 7, 'here\n  there']
    cli.run('fmt', '--check', path, status=1)
    assert path.read_bytes() == src.encode()
    cli.run('fmt', path)
    cli.run('fmt', '--check', path)
    canonical = path.read_text(encoding='utf-8')
    assert canonical != src and cli.evaluate(path, probe) == before
    assert [(k, t) for k, t in tokens(cli, canonical) if not t.isspace()] == [
        (k, t) for k, t in tokens(cli, src) if not t.isspace()]
    original = other.read_bytes()
    cli.run('fmt', 'pretty', '--check', status=1)
    assert other.read_bytes() == original
    cli.run('fmt', 'pretty')
    revised = other.read_bytes()
    assert revised != original and b'// do not erase' in revised
    cli.run('fmt', '--check', 'pretty')
    cli.run('fmt', path, other)
    assert path.read_bytes() == canonical.encode() and other.read_bytes() == revised
    assert untouched.read_bytes() == b'let   unformatted =     1'
    bad = cli.write('unsafe.mz', 'part   lead : Poly { score { | [c4 g4:q | }\n')
    original = bad.read_bytes()
    cli.run('fmt', bad, status=3)
    assert bad.read_bytes() == original
    cli.run('fmt', 'absent.mz', status=2)


def library(cli):
    # No std/ or packs/ next to the executable, importer or working directory.
    # piano imports voicings, which imports gestures; verify transitive membership too.
    imports = [f'use "{folder}/{name}.mz" as lib_{name}\n'
               for folder, names in [('std', STD), ('packs', PACKS)] for name in names
               if name not in ('voicings', 'gestures')]
    path = cli.write('detached/piece.mz', 'piece detached\n' + ''.join(imports) + 'form a:1\n')
    report = cli.evaluate(path)
    embedded = [f for f in report['files'] if f['role'] == 'embedded_library']
    assert all(f['imported_by'] for f in embedded)
    assert sorted(Path(f['path']).stem for f in embedded) == sorted(STD + PACKS)

    def importers(module):
        found, = [f for f in embedded if Path(f['path']).stem == module]
        return {Path(p).stem for p in found['imported_by']}

    assert 'piano' in importers('voicings') and 'voicings' in importers('gestures')
    assert cli.evaluate(path, '[lib_checks.pitch_name(61), lib_sonatina.cc_vibrato(127, 2beats), '
                        'lib_plugins.chimera_gain_db(-9)]') == ['C#4', {'cc': 21, 'at': 2, 'value': 1}, 0.5]
    probe = cli.write('detached/probe.mz', 'use "std/checks.mz" as chk\n')
    expr = 'chk.pitch_name(61)'
    replacement = cli.write('replacement/std/checks.mz', 'fn pitch_name(x) = "overridden"\n')
    for root in (replacement.parent, replacement.parent.parent):
        assert cli.evaluate(probe, expr, override=root) == 'overridden'
    assert cli.evaluate(probe, expr) == 'C#4'
    cli.write('detached/std/checks.mz', 'fn pitch_name(x) = "local"\n')
    cli.error('check', probe, code='E0370')
    cli.write('detached/probe.mz', 'use "./std/checks.mz" as chk\n')
    assert cli.evaluate(probe, expr) == 'local'


def expressions(cli):
    path = cli.write('probes.mz', '''piece probes
form a:1
let xs = [1, 2, 3]
let F1 = 16%3
fn add(x, y = 2) = x + y
let cell = note(C4, 1beats / 7)
part lead : Poly { score { | c4:q e4:q g4:q c5:q | } }
track line = lead -> synth.studio() -> master
''')
    for expr, expected in [
        ('map(xs, fn(x) => x * 1beats)', '[1beats, 2beats, 3beats]'),
        ('1 / 2Hz', '0.5s'), ('1 / 500ms', '2Hz'), ('1/4beats', '0.25beats'),
    ]:
        assert cli.run('eval', path, expr).stdout.decode().strip() == expected, expr
    probes = [
        ('{n: len(notes(lead)), at: 2beats, xs: xs}', {'n': 4, 'at': 2, 'xs': [1, 2, 3]}),
        ('{...{a: xs[-1]}, b: [...xs[1..3], add(F1, y = 3)]}', {'a': 3, 'b': [2, 3, 4]}),
        ('[false && fail("eager"), true || fail("eager"), if false { 1 / 0 } else { add(7) }]',
         [False, True, 9]),
        ('[1s + 500ms == 1.5s, 100Hz * 50% == 50Hz, 1kHz * 2s == 2000, C4 + 7st == G4]',
         [True] * 4),
        ('[ticks(span(cell.repeat(7))), ticks(span(cell.repeat(7, span = 1beats)))]', [PPQ + 1, PPQ]),
    ]
    for expr, expected in probes:
        assert cli.evaluate(path, expr) == expected, expr
    curve = cli.evaluate(path, 'curve([[0beats, 400Hz], [4beats, 2000Hz]])')
    assert curve['points'] == [[0, 400], [4, 2000]]
    synth = cli.evaluate(path, 'synth.studio(cutoff_hz = 1234Hz)')
    assert synth['type_id'] == 'synth.studio' and synth['params']['cutoff_hz'] == 1234
    for expr in ('nope + 1', '1 +', '1 / 0', '1s + 1', '1 / 4beats', 'xs[3]', 'xs[1.5]',
                 'if 0 { 1 } else { 2 }', 'sqrt(-1)', 'synth.studio(cutoff_hz = 20ms)'):
        cli.error('eval', path, expr)


def spelling(cli):
    path = cli.write('spelling.mz', 'piece spelling\nform a:1\n')
    typo = cli.write('pitches.mz', 'piece accidentals\nform a:1\nlet pitches = [Fs3, C4]\n')
    d = cli.data('check', typo, '--no-daemon', '--json', status=3)['error']['diagnostic']
    start = typo.read_bytes().index(b'Fs3')
    assert (Path(d['file']), d['line'], d['code'], d['token']) == (typo, 3, 'E0320', 'Fs3'), d
    assert (d['site']['start'], d['site']['end']) == (start, start + 3) and 'F#3' in d['message'], d
    for name, pitch in [('Fs3', 'F#3'), ('Cs4', 'C#4'), ('gs5', 'G#5')]:
        d = cli.evaluate(path, name, status=3)['error']['diagnostic']
        assert (d['file'], d['code'], d['token']) == ('<eval>', 'E0320', name), d
        assert (d['site']['start'], d['site']['end']) == (0, len(name)) and pitch in d['message'], d
    for expr, code in [('Fs3()', 'E0321'), ('Fs30', 'E0320'), ('Xs3', 'E0320'), ('Gs9', 'E0320')]:
        d = cli.evaluate(path, expr, status=3)['error']['diagnostic']
        assert d['code'] == code and '#' not in d['message'], d
    assert cli.evaluate(path, '[F#3, Gb3, C#4, Db4]') == [54, 54, 61, 61]
    bound = cli.write('bound.mz', 'let Fs3 = 7\nfn local(Fs3) = Fs3\n')
    assert cli.evaluate(bound, '[Fs3, local(9), F#3]') == [7, 9, 54]
    d = cli.evaluate(path, 'fx.filter()', status=3)['error']['diagnostic']
    assert d['code'] == 'E0340' and 'fx.lp' in d['message'] and 'bmz devices list' in d['message'], d


def snippet(location, path):
    assert Path(location['file']).name == path.name, location
    site = location['span']
    raw = path.read_bytes()
    assert 0 <= site['start'] < site['end'] <= len(raw), site
    return raw[site['start']:site['end']].decode('utf-8')


def interval_grid(bars, tick, seconds):
    cursor = (0, 0)
    for bar in bars:
        assert (bar['start_tick'], bar['start_s']) == cursor
        for beat in bar['beats']:
            assert (beat['start_tick'], beat['start_s']) == cursor
            assert beat['end_tick'] > cursor[0] and beat['end_s'] > cursor[1]
            cursor = (beat['end_tick'], beat['end_s'])
        assert (bar['end_tick'], bar['end_s']) == cursor
    assert cursor == (tick, seconds)


def projects(cli):
    project = cli.root / 'corpus' / PROJECT
    full = cli.evaluate(project)
    lead = cli.evaluate(project / 'lead.mz')
    assert full['piece'] == lead['piece'] == 'polyrhythm_etude'
    assert full['isolated'] is False and lead['isolated'] is True
    assert {Path(f['path']).name for f in full['files']
            if f['active'] and f['role'] in ('spine', 'directory_member')} == {
        'spine.mz', 'lead.mz', 'bass.mz', 'drums.mz'}
    assert not any(Path(f['path']).name in ('bass.mz', 'drums.mz') for f in lead['files'])
    assert {t['node']: t['gain_db'] for t in full['tracks']} == {
        'bass_trk': -3.5, 'drums': -2, 'ostinato_trk': -5.5, 'flute_trk': -2.5}
    assert {t['node'] for t in lead['tracks']} == {'ostinato_trk', 'flute_trk'}
    for report in (lead, full):
        timeline = report['timeline']
        sections = timeline['sections']
        assert timeline['ppq'] == PPQ and len(timeline['bars']) == 36
        assert [s['id'] for s in sections] == ['intro#1', 'verse#1', 'chorus#1', 'bridge#1',
                                               'chorus#2', 'outro#1']
        assert [s['start_tick'] for s in sections] == [n * PPQ for n in (0, 16, 48, 80, 94, 126)]
        duration = 126 * 60 / 118 + 16 * 60 * log(118 / 92) / (118 - 92)
        assert isclose(timeline['total_s'], duration, abs_tol=1e-7)
        interval_grid(timeline['bars'], 142 * PPQ, timeline['total_s'])
        for bar in timeline['bars'][20:24]:
            assert bar['section'] == 'bridge#1'
            assert [b['end_tick'] - b['start_tick'] for b in bar['beats']] == [PPQ // 2] * 7
        local = timeline['local_bars']['ostinato']
        interval_grid(local, 142 * PPQ, timeline['total_s'])
        for occurrence in ('chorus#1', 'chorus#2'):
            lengths = [b['end_tick'] - b['start_tick'] for b in local if b['section'] == occurrence]
            assert lengths == [5 * PPQ // 2] * 12 + [2 * PPQ]
        assert [c['symbol'] for c in sections[1]['harmony']] == ['Dm9', 'G13', 'Fmaj7', 'C/E'] * 2
        automation, = timeline['automations']
        assert (automation['start_tick'], automation['end_tick']) == (94 * PPQ, 126 * PPQ)
        assert automation['smooth'] and 'ostinato_trk' in automation['node_path']
        assert (automation['from_value'], automation['to_value']) == (1400, 3400)
        melody = report['performed']['melody']
        note, = [t for t in melody['tones'] if t['start_tick'] == 96 * PPQ]
        assert note['pitch_midi'] == 81 and note['end_tick'] == 97 * PPQ
        origin = report['part_performance']['melody']
        key = str(note['score_tone_id'])
        assert 'a5' in snippet(origin['tone_sources'][key], project / 'lead.mz')
        assert 'chorus#2' in snippet(origin['tone_placements'][key], project / 'lead.mz')
        flute = report['target_performances'][report['track_performances']['flute_trk']]
        assert flute['winds'] and not melody['winds']
    first = full['performed']['bass']['tones'][0]
    assert (first['start_tick'], first['end_tick'], first['pitch_midi']) == (0, 3 * PPQ, 38)
    source = full['part_performance']['bass']['tone_sources'][str(first['score_tone_id'])]
    assert snippet(source, project / 'bass.mz').startswith('d2')
    assert isclose(first['release_s'], 3 * 60 / 118 * 0.88, abs_tol=1e-6)
    assert full['recording_identity']['source_sha256'] != lead['recording_identity']['source_sha256']

    # An unfinished sibling must not poison a single-file load, or appear as a real bus.
    cli.write('split/spine.mz', 'piece split\nform a:1\nlet level = -3dB\n')
    player = cli.write('split/part.mz', 'part line : Poly = note(C4, 4beats)\n'
                       'track solo = line -> synth.studio() -> room @ level\n')
    cli.write('split/mix.mz', 'bus room = [hp(60Hz)] -> master\nfn unfinished(\n')
    isolated = cli.evaluate(player)
    assert isolated['assumed_buses'] == ['room'] and isolated['tracks'][0]['gain_db'] == -3
    cli.error('check', 'split')
    cli.write('split/mix.mz', 'bus room = [hp(60Hz)] -> master\n')
    assert cli.evaluate('split')['assumed_buses'] == []
    cli.write('split/source.mz', 'let private_level = -12dB\n')
    cli.write('split/spine.mz', 'piece split\nuse "source.mz" as src\nform a:1\nlet level = src.private_level\n')
    assert cli.evaluate(player, 'level') == -12
    cli.error('eval', player, 'src.private_level')
    cli.write('cycle/a.mz', 'use "b.mz"\n')
    cli.write('cycle/b.mz', 'use "a.mz"\n')
    cli.error('check', 'cycle/a.mz', code='E0369')

    # The expression borrows the entry's scope, not its diagnostic offsets.
    module = cli.write('probe/lib.mz', '// é\nfn invoke(x) = if x { warn("in library"); fail("from lib") } else { 7 }\n')
    target = cli.write('probe/song.mz', '''piece song
use "lib.mz" as lib
form a:1
let notice = warn("compiled")
fn wrap(x) = lib.invoke(x)
''')
    ok = cli.run('eval', target, '[wrap(false), warn("evaluated")]', '--json')
    assert json.loads(ok.stdout) == [7, None]
    assert ok.stderr.count(b'W0303') == 2 and b'song.mz:4:' in ok.stderr and b'<eval>:1:' in ok.stderr
    for expr, code, line, span in [('1 +', 'E0114', 1, (3, 3)),
                                   ('1 +\n missing', 'E0320', 2, (5, 12)),
                                   ('1 / 0', 'E0334', 1, (0, 5))]:
        failure = cli.run('eval', target, expr, '--json', status=3)
        d = json.loads(failure.stdout)['error']['diagnostic']
        assert failure.stderr.count(b'W0303') == 1
        assert (d['file'], d['code'], d['line']) == ('<eval>', code, line), d
        assert (d['site']['start'], d['site']['end']) == span, d
        assert d['column'] == len(expr[:span[0]].split('\n')[-1]) + 1 and d['token'] == expr[slice(*span)], d
    for mode, prefix in [('eval', ''), ('check', 'piece typo\nform a:1\nlet v = ')]:
        source = prefix + '["É", .25]'
        args = ('eval', target, source) if mode == 'eval' else ('check', cli.write('probe/typo.mz', source))
        bad = cli.data(*args, '--json', status=3)['error']
        d = bad['diagnostic']
        col = source.splitlines()[-1].index('.') + 1
        assert (d['code'], d['line'], d['column'], d['token']) == ('E0114', len(source.splitlines()), col, '.25'), d
        assert d['site']['start'] == source.encode().index(b'.25'), d
        assert f":{d['line']}:{col}:" in bad['message'] and '0.25' in bad['message'], bad
    rejected = cli.run('eval', target, 'wrap(true)', '--json', status=3)
    assert rejected.stderr.count(b'W0303') == 2 and b'lib.mz:2:' in rejected.stderr
    assert b'related: <eval>:1 ' in rejected.stderr
    failure = json.loads(rejected.stdout)['error']['diagnostic']
    assert (Path(failure['file']), failure['line'], failure['code']) == (module, 2, 'E0337')
    chain = failure['related_locations']
    assert [(Path(row['file']).name, row['line']) for row in chain] == [('song.mz', 5), ('<eval>', 1)]
    assert module.read_bytes()[failure['site']['start']:failure['site']['end']] == b'fail("from lib")'


def performances(cli):
    # REF W_cli_eval: repeated equal arguments must keep distinct pitch origins, even after a roll.
    source = '''piece origins
meter 4/4
tempo 120bpm
form a:1
fn hit(x) = note(x, 1beats)
fn phrase(x) = hit(x)
let pitches = [c4, c4, c4]
part lead : Poly {
  score { | #{seq(map(pitches, phrase))} #{phrase(60)} | }
  with displace(10ms), roll(2)
}
track line = lead -> synth.studio() -> master
'''
    path = cli.write('origins.mz', source)
    original = cli.evaluate(path)
    prefix = '// déplacé\n'
    cli.write('origins.mz', prefix + source)
    moved = cli.evaluate(path)
    assert original['recording_identity']['source_sha256'] != moved['recording_identity']['source_sha256']
    assert original['recording_identity']['timeline_sha256'] == moved['recording_identity']['timeline_sha256']
    positions = [m.start() for m in re.finditer(rb'c4|60', path.read_bytes())]
    performance = moved['performed']['lead']
    tones = performance['tones']
    assert len(tones) == len(performance['allocations']) == 8
    assert len({t['tone_id'] for t in tones}) == 8
    assert len({t['score_tone_id'] for t in tones}) == 4
    origins = moved['part_performance']['lead']
    for i, tone in enumerate(tones):
        key = str(tone['score_tone_id'])
        pitch = origins['tone_pitch_sources'][key]
        assert pitch['span']['start'] == positions[i // 2]
        assert snippet(pitch, path) == ('c4' if i < 6 else '60')
        calls = [snippet(c, path) for c in origins['tone_calls'][key]]
        outer = ['map(pitches, phrase)', 'seq(map(pitches, phrase))'] if i < 6 else ['phrase(60)']
        assert calls == ['note(x, 1beats)', 'hit(x)', *outer], calls
        old = original['performed']['lead']['tones'][i]
        for field in ('pitch_midi', 'onset_s', 'release_s', 'velocity', 'voice'):
            assert tone[field] == old[field], (field, tone, old)
    traced = cli.data('trace', path, '--node', 'line', '--section', 'a#1', '--json')
    assert traced['origins']['calls'] == origins['tone_calls'][str(traced['score_tone_id'])]

    # Layering changes the performance chosen by a track, never the generic score projection.
    piece = '''piece layers
meter 4/4
tempo 120bpm
form a:1
part lead in a : Poly {
  score { | g4:h a4:h | }
  with vibrato(5Hz, 20c, 30ms)
}
'''
    a = 'track synth_layer = lead -> synth.studio() -> master\n'
    b = 'track bow_layer = lead -> synth.string_instrument() -> master\n'
    first = cli.evaluate(cli.write('layers.mz', piece + a + b))
    last = cli.evaluate(cli.write('layers.mz', piece + b + a))
    for field in ('track_performances', 'ambiguous_parts'):
        assert first[field] == last[field]
    for report in (first, last):
        names = report['track_performances']
        assert names['synth_layer'] == report['performed']['lead']['name']
        assert names['bow_layer'] != names['synth_layer']
        assert sorted(report['ambiguous_parts']['lead']) == sorted(names.values())
        violin = report['target_performances'][names['bow_layer']]
        assert len(violin['strings']) == 2
        assert [t['pitch_midi'] for t in violin['tones']] == [67, 69]

    # Mixed meter, a short pickup, and a fixed tail at the final ramp tempo (REF W_transport).
    path = cli.write('transport.mz', '''piece transport
pickup 0.5beats
meter 4/4, a#1 [bar 2]: 3/8
tempo ramp(160bpm -> 97bpm)
tail 0.25s
form a:2 a:1
part keys in pickup = note(C4, 0.5beats)
part keys in a = note(D4, 1beats)
part poly in a#1 : Poly {
  meter 5/8
  score { | c4:q. e4:q | }
}
track piano = keys -> synth.studio() -> master
track voice = poly -> synth.studio() -> master
''')
    timeline = cli.evaluate(path)['timeline']
    assert [b['bar'] for b in timeline['bars']] == [0, 1, 2, 3]
    assert len(timeline['local_bars']['poly']) == 5
    interval_grid(timeline['bars'], 10 * PPQ, timeline['total_s'])
    interval_grid(timeline['local_bars']['poly'], 10 * PPQ, timeline['total_s'])
    tail = timeline['export_tail']
    assert tail['start_s'] == timeline['total_s'] and tail['until_silent'] is False
    assert (tail['start_tick'], tail['end_tick']) == (9_600_000, 9_988_000)
    assert isclose(tail['end_s'] - tail['start_s'], 0.25)


def gates(cli):
    path = cli.write('blank.mz', 'piece blank\nmeter 4/4\ntempo 120bpm\nform a:4\n')
    empty = cli.evaluate(path)
    assert empty['parts'] == {} and empty['tracks'] == [] and empty['timeline']['total_s'] == 8
    assert cli.check(path) == []
    # Reused source sites do not collapse repeated sections; two generic
    # players of one part do not duplicate a performance diagnostic either.
    path = cli.write('overlap.mz', '''piece overlap
form a:1 a:1 b:1
part lead : Poly with vibrato(rate = 4Hz), vibrato(rate = 6Hz)
part lead in a : Poly { score { | c4:h d4:h | } }
part lead in b : Poly { score { | e4:w | } }
track first = lead -> synth.studio() -> master
track second = lead -> synth.studio() -> master
''')
    overlaps = [r for r in cli.check(path) if r['gate_id'] == 'compile.W0370']
    assert sorted((r['section'], r['detail']['Diagnostic']['affected_notes']) for r in overlaps) == [
        ('a#1', 2), ('a#2', 2), ('b#1', 1)]
    for row in overlaps:
        detail = row['detail']['Diagnostic']
        assert detail['part'] == 'lead' and detail['previous_modifier']['span']['start'] < row['location']['span']['start']
    head = 'piece rules\nmeter 4/4\ntempo 120bpm\nform a:1\n'
    score = 'part lead : MonoLegato {\n  score { | c4:q d4:q e4:q f4:q | }\n  with gate(100%)\n}\n'
    track = 'track line = lead -> synth.studio() -> master\n'
    rules = 'check lead: monophonic(1/32beats), range(C4..F4)\n'
    path = cli.write('rules.mz', head + score + track + rules)
    rows = cli.check(path)
    assert metric(rows, 'range')['status'] == 'Passed'
    mono = metric(rows, 'monophonic')
    assert mono['value'] == 0 and isclose(mono['threshold'], 0.5 / 32)
    cli.write('rules.mz', head + score.replace('gate(100%)', 'gate(100%), releases(24, 0.5, 400ms)')
              + track + rules + 'let xs = [1, 2, 3]\ncheck len(xs) > 5, "need more points"\n')
    rows = cli.check(path, status=1)
    assert Counter(r['gate_id'] for r in rows if r['status'] == 'Failed') == Counter(['assert', 'monophonic', 'range'])
    assert metric(rows, 'range')['value'] == 89
    assert isclose(metric(rows, 'monophonic')['value'], 0.4, abs_tol=1e-7)
    assertion = metric(rows, 'assert')['detail']['Assertion']
    assert assertion['message'] == 'need more points'
    assert assertion['comparison'] == {'op': 'Gt', 'lhs': '3', 'rhs': '5'}
    inspection = cli.evaluate(path)
    assert metric(inspection['failing_checks'], 'assert')['detail']['Assertion'] == assertion
    failed, = inspection['assertions']
    assert failed['passed'] is False and failed['message'] == assertion['message']
    assert cli.evaluate(path, 'len(xs) * 2') == 6
    for args, status in [(('eval', path, '--json'), 0), (('check', path, '--json'), 1), (('tokens',), 0)]:
        reader, writer = os.pipe()
        os.close(reader)
        with os.fdopen(writer, 'wb') as closed:
            p = cli.run(*args, status=status, stdout=closed)
            assert b'broken pipe' not in p.stderr.lower(), p.stderr
    cli.write('rules.mz', head + score + track + 'check lead: range(< F4), range(<= F4)\n')
    rows = cli.check(path, status=1)
    assert sorted(r['status'] for r in rows if r['gate_id'] == 'range') == ['Failed', 'Passed']
    cli.write('rules.mz', head + score.replace(' e4:q f4:q', '') + track + 'check lead: overrun\n')
    rows = cli.check(path)
    assert metric(rows, 'compile.W0301')['status'] == 'Warned'
    assert metric(rows, 'sample.overrun')['status'] == 'Unverified'
    for invalid, code in [('check absent: range(C4..F4)', 'E0419'), ('check 1', 'E0422'),
                          ('check true, 1', 'E0423'), ('check lead: range(< 4s)', 'E0414')]:
        cli.write('rules.mz', head + score + track + invalid + '\n')
        cli.error('check', path, code=code)
    cli.error('check', path, '--not-a-flag', status=2)
    cli.error('eval', 'absent.mz', status=4)


def static_gate_inputs(cli):
    # REF X_perform_repairs: generated releases still belong to their source
    # syllables, even when the release starts in the next bar or after the form.
    breath = '''piece breath
meter 4/4
tempo 120bpm
key C major
form a:3
part vox in a : Vocal(voice = "alto", mode = Melody) {
  score { | c4:q d4:q e4:q f4:q | r:h r:h | c4:q d4:q e4:q f4:q | }
  lyrics "one two three four five six se ven"
  with gate(100%)
}
check vox: prosody(max_phrase = 2.5s)
'''
    for joined in (False, True):
        source = breath.replace('gate(100%)', 'gate(100%), releases(0, 0.5, 2s)') if joined else breath
        path = cli.write('breath.mz', source)
        rows = cli.check(path, status=int(joined))
        phrase = metric(rows, 'prosody.max_phrase')
        coda = metric(rows, 'prosody.syllable_coda')
        assert phrase['value'] == (8 if joined else 2) and phrase['threshold'] == 2.5
        assert coda['value'] == (6 if joined else 0) and coda['threshold'] == 0
        assert phrase['status'] == coda['status'] == ('Failed' if joined else 'Passed')
        assert metric(rows, 'prosody.stress_meter')['status'] == 'Passed'
        assert metric(rows, 'prosody.consonant_cluster')['status'] == 'Passed'
        inspection = cli.evaluate(path)
        assert len(rows) == 4 and inspection['warnings'] == []
        assert inspection['failing_checks'] == ([phrase, coda] if joined else [])
        tones = inspection['performed']['vox']['tones']
        written = {t['tone_id']: t for t in tones if not t['extra']}
        generated = [t for t in tones if t['extra']]
        assert len(written) == 8 and len(generated) == (8 if joined else 0)
        for hit in generated:
            original = written[hit['score_tone_id']]
            assert hit['lyric'] == original['lyric'] and hit['lyric']
            assert hit['phones'] == original['phones'] and hit['phones']

    rule = 'check t: overrun, zone_coverage'
    for bound in (False, True):
        route = ('part keys in a = note(C4, 4beats)\ntrack t = keys -> ' if bound else 'track t = ')
        path = cli.write('binding.mz', f'piece binding\nform a:1\n{route}synth.studio() -> master\n{rule}\n')
        rows = cli.check(path, status=0 if bound else 1)
        inspection = cli.evaluate(path)
        assert inspection['warnings'] == []
        assert inspection['failing_checks'] == ([] if bound else rows)
        if bound:
            assert [r['gate_id'] for r in rows] == ['sample.overrun', 'zone_coverage']
            for row in rows:
                assert row['status'] == 'Unverified' and row['detail'] == {'Unevaluated': 'NotZoneSampler'}
        else:
            row, = rows
            assert row['gate_id'] == 'target.unresolved' and row['target'] == 't' and row['status'] == 'Failed'
            assert row['value'] == 2 and row['threshold'] is None and row['detail'] == {'Unevaluated': 'NoBoundPart'}
            assert snippet(row['location'], path).strip() == rule


def samples(cli):
    # One second of non-silent PCM. With the same held duration only the octave-up note runs out.
    with wave.open(str(cli.root / 'test.wav'), 'wb') as wav:
        wav.setparams((1, 2, 8000, 0, 'NONE', 'not compressed'))
        wav.writeframes(b'\x00\x20\x00\xe0' * 4000)
    source = ('piece zones\nmeter 4/4\ntempo 60bpm\nform a:1\n'
              'part keys : Poly {\n  score { | c4:q c5:q r:h | }\n  with gate(100%)\n}\n'
              'track piano = keys -> {} -> master\n')
    device = 'sampler.zones([{path: "test.wav", root: C4, lokey: C4, hikey: C5}])'
    path = cli.write('samples.mz', source.replace('{}', device) + 'check piano: sample_overrun, zone_coverage\n')
    rows = cli.check(path, status=1)
    overrun = metric(rows, 'sample.overrun')
    assert overrun['status'] == 'Failed' and overrun['value'] == 1
    assert [n['pitch_midi'] for n in overrun['detail']['Notes']] == [72]
    assert metric(rows, 'zone_coverage')['status'] == 'Passed'
    sfz = source.replace('{}', 'sampler.sfz("keys.sfz")') + 'check piano: zone_coverage\n'
    cli.write('samples.mz', sfz)
    rows = cli.check(path)
    assert metric(rows, 'zone_coverage')['status'] == 'Unverified'
    assert metric(rows, 'compile.W0350')['status'] == 'Unverified'
    cli.write('keys.sfz', '#include "piano.inc"\n')
    rows = cli.check(path)
    assert metric(rows, 'zone_coverage')['status'] == 'Unverified'
    assert 'piano.inc' in metric(rows, 'compile.W0350')['detail']['Diagnostic']['message']
    cli.write('piano.inc', '#include "keys.sfz"\n')
    cycle = metric(cli.check(path, status=1), 'compile.E0500')
    assert 'recursive include' in cycle['detail']['Diagnostic']['message']
    cli.write('piano.inc', '#include ""\n')
    assert 'malformed include' in metric(cli.check(path, status=1), 'compile.E0500')['detail']['Diagnostic']['message']
    cli.write('keys.sfz', '<region> sample=absent.wav lokey=60 hikey=72\n')
    rows = cli.check(path)
    assert metric(rows, 'zone_coverage')['status'] == 'Passed'
    assert 'absent.wav' in metric(rows, 'compile.W0350')['detail']['Diagnostic']['message']
    cli.write('keys.sfz', '<region> sample=test.wav key=60\n')
    missing = metric(cli.check(path, status=1), 'zone_coverage')
    assert missing['status'] == 'Failed' and missing['value'] == 1
    cli.write('keys.sfz', '<region> sample=test.wav lokey=60 hikey=72\n')
    rows = cli.check(path)
    assert metric(rows, 'zone_coverage')['status'] == 'Passed' and not any(r['severity'] == 'Warn' for r in rows)

    # No coverage declaration is required to discover an unavailable device.
    missing = 'sampler.zones([{path: "missing.wav", root: C4}])'
    cli.write('samples.mz', source.replace('{}', missing) +
              'track external = keys -> plugin("unconfigured") -> master\n')
    rows = cli.check(path)
    warnings = [r for r in rows if r['gate_id'] == 'compile.W0350']
    assert len(warnings) == 2 and all(r['status'] == 'Unverified' for r in warnings)
    assert {snippet(r['location'], path) for r in warnings} == {missing, 'plugin("unconfigured")'}
    insert = 'convolution("room.wav")'
    cli.write('samples.mz', source.replace('{}', 'synth.studio() -> [' + insert + ']'))
    assert metric(cli.check(path), 'compile.W0350')['status'] == 'Unverified'
    cli.write('room.wav', 'not a wave')
    broken = metric(cli.check(path, status=1), 'compile.E0500')
    assert broken['status'] == 'Failed' and snippet(broken['location'], path) == insert
    shutil.copyfile(cli.root / 'test.wav', cli.root / 'room.wav')
    assert cli.check(path) == []


if __name__ == '__main__':
    if not __debug__ or len(sys.argv) != 2:
        raise SystemExit('usage: python3 tools/check-writing.py build/bmz (assertions required)')
    with tempfile.TemporaryDirectory(prefix='bmz-writing-', dir='/tmp') as directory:
        cli = Cli(Path(sys.argv[1]).resolve(strict=True), Path(directory))
        corpus(cli)
        syntax(cli)
        library(cli)
        expressions(cli)
        spelling(cli)
        projects(cli)
        performances(cli)
        gates(cli)
        static_gate_inputs(cli)
        samples(cli)
        print('Writing passed: tokens, fmt, imports, expressions, clocks, origins, performance and static gates')
