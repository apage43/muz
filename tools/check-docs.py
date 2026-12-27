#!/usr/bin/env python3
"""Exercise the embedded manual with only the executable in a private installation."""

from pathlib import Path
import re
import runpy
import sys
import tempfile

Cli = runpy.run_path(str(Path(__file__).with_name('check-writing.py')))['Cli']

TOPICS = {
    'index': ['readme'],
    'lang': ['language', 'language-reference', 'syntax'],
    'check': ['checks', 'gates', 'cli', 'cli-and-gates'],
    'desk': ['collab', 'desk-and-collaboration'],
    'architecture': ['arch'],
    'friction': ['composer-friction'],
    'fields': [],
    'std': ['stdlib', 'library'],
    'packs': ['pack'],
    'skills': [],
}


def manual(cli):
    assert b'docs' in cli.run('--help').stdout
    assert b'TOPIC' in cli.run('docs', '--help').stdout
    index = cli.run('docs').stdout.decode()
    pages = {}
    for name, aliases in TOPICS.items():
        assert f'bmz docs {name}' in index
        page = cli.run('docs', name).stdout.decode()
        assert page.startswith('# ') and page.endswith('\n')
        assert (page == index) == (name == 'index')
        assert str(cli.root) not in page and '/home/' not in page and 'crates/muz-' not in page
        for alias in [name, *aliases]:
            result = cli.data('docs', f' {alias.upper()} ', '--json')
            assert result == {'topic': name, 'markdown': page}, alias
        pages[name] = page
    bad = cli.run('docs', 'missing', status=2)
    assert not bad.stdout and b'unknown docs topic' in bad.stderr and b'fields' in bad.stderr
    cli.error('docs', 'missing', status=2)
    cli.error('docs', 'fields', 'another', status=2)
    assert not (cli.root / '.bmz').exists()
    return pages


def examples(cli, pages):
    tested = set()
    for name in ('lang', 'std', 'packs'):
        for block in re.findall(r'^```mz\n(.*?)^```$', pages[name], re.M | re.S):
            piece = re.search(r'^piece (\w+)$', block, re.M)[1]
            path = cli.write(piece + '.mz', block)
            rows = cli.check(path)
            assert all(row['status'] == 'Passed' for row in rows), piece
            tested.add(piece)
    assert {'study', 'colour', 'pulses', 'switches'} <= tested
    study = cli.evaluate('study.mz')
    assert [n['pitch_midi'] for n in study['performed']['reed']['tones']] == [60, 67, 60, 67, 62, 69, 62, 69]
    assert len(cli.evaluate('pulses.mz')['performed']['pulse']['tones']) == 3
    assert cli.data('render', 'colour.mz', '--json', '-o', 'colour.wav')['rms'] > 0
    assert b'4beats' in cli.run('eval', 'study.mz', 'span(line)').stdout
    fields = pages['fields']
    for signature in ('note(pitch:pitch, [dur:num], [velocity|vel:num]', 'pattern.repeat(n:num, *, [span:num])',
                      '`n.onset` (s, read and write)', '`n.in_bar` (beats, read only)', 'note.velocity',
                      'delay.read(delay_s|delay:s', 'filter.svf_lp(input:scalar', 'env.adsr([attack:fixed s]',
                      'osc.sine(freq:Hz)', 'humanize([timing|time:num]', 'curve.integral(num, num)'):
        assert signature in fields, signature
    written = cli.evaluate('study.mz', 'notes(line)[0]')
    assert all(f'`{key}`' in fields for key in written)
    for folder in ('std', 'packs'):
        modules = re.findall(rf'^## {folder}/(\w+)\.mz$', pages[folder], re.M)
        assert len(modules) == len(set(modules))
        assert set(modules) == {p.stem for p in (Path(__file__).resolve().parents[1] / folder).glob('*.mz')}
    assert 'fn solo_violin( profile = profiles.solo_lyric' in pages['std']
    assert 'fn cc_dynamics(value, at = 0beats)' in pages['packs']
    for workflow in ('note', 'request', 'ab', 'visualizer'):
        assert f'# bmz-{workflow} ' in pages['skills']


if __name__ == '__main__':
    with tempfile.TemporaryDirectory() as directory:
        cli = Cli(Path(sys.argv[1]).resolve(), Path(directory))
        examples(cli, manual(cli))
    print('Offline manual: detached topics, aliases, diagnostics, compiler signatures and author examples passed')
