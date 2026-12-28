"""Check every shipped source, then each whole piece: python3 tools/check-examples.py build/bmz."""

import argparse
import json
from math import isfinite
from pathlib import Path
import re
import runpy
import subprocess
import tempfile


acoustic = runpy.run_path(str(Path(__file__).with_name('check-acoustic.py')))
writing = acoustic['writing']


def check_piece(cli, rel, rules):
    path = Path('corpus') / rel
    root = cli.root / 'corpus'
    # Only the band uses a vocal track. With empty configuration BMZ discloses
    # the built-in voice as W0363. W0364 and render.vocal_fallback would mean
    # a configured singer failed, not the intended unconfigured realization.
    vocal = rel == Path('examples/centrifuge_band.mz')
    flags = ['--allow-vocal-fallback'] if vocal else []
    p = cli.run('check', path, '--no-daemon', '--audio', '--json', *flags,
                override=root, timeout=900)
    stderr = p.stderr.decode().strip()
    if vocal:
        assert re.fullmatch(r'vocal: W0363\b.*', stderr), stderr
    else:
        assert not stderr, stderr

    rows = json.loads(p.stdout, parse_constant=writing['reject_constant'])
    assert isinstance(rows, list), rows
    warnings = []
    passed = []
    for row in rows:
        name, target, status = row['gate_id'], row['target'], row['status']
        assert isinstance(name, str) and name and isinstance(target, str), row
        assert row['severity'] == acoustic['SEVERITY'][status], row
        if status == 'Skipped':
            assert row['value'] is None and row['detail']['Skipped']['scope'] in ('section', 'named'), row
            continue
        value = row['value']
        if type(value) in (int, float):
            assert isfinite(value), row
        else:
            assert name in acoustic['TELEMETRY'] and value in ('NaN', '-inf', 'inf'), row
        if status == 'Warned':
            warnings.append(name)
        else:
            assert status in ('Passed', 'Measured'), row
        if row['analysis'] is not None and name not in acoustic['TELEMETRY']:
            assert target == 'master' and status == 'Passed', row
            passed.append(name)
    assert warnings == (['compile.W0363'] if vocal else []), ('unexpected warning set', warnings)
    assert sorted(passed) == sorted(rules), ('expected master rules', rules, 'got', passed)

    # Empty/static-only reports and silent or truncated renders are not passes,
    # even for the tutorial, which declares no master checks.
    loudness = acoustic['metric'](rows, 'telemetry.lufs')
    peak = acoustic['metric'](rows, 'telemetry.true_peak_dbtp')
    for row in (loudness, peak):
        assert type(row['value']) in (int, float), row
    frames = loudness['analysis']['frames']
    acoustic['window'](rows, None, 0, frames)
    timeline = cli.evaluate(path, override=root)['timeline']
    form = timeline['total_s'] * 48000
    assert type(frames) is int and frames >= form - 1, (frames, form)
    if timeline['tail_s'] is not None:
        expected = form + timeline['tail_s'] * 48000
        assert abs(frames - expected) <= 1, (frames, expected)
    print(f"{rel}: {frames} frames, {loudness['value']:.2f} LUFS, {peak['value']:.2f} dBTP, "
          f"{len(passed)} master rules passed, warnings: {', '.join(warnings) or 'none'}", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('--smoke', action='store_true',
                        help='Check all static targets and only the BMZ tutorial audio; not a release gate')
    args = parser.parse_args()
    if not __debug__:
        parser.error('assertions required')
    with tempfile.TemporaryDirectory(prefix='bmz-examples-', dir='/tmp') as directory:
        cli = writing['Cli'](args.binary.resolve(strict=True), Path(directory))
        writing['corpus'](cli)
        examples = writing['EXAMPLES']
        targets = {writing['DECISION']: []}
        if not args.smoke:
            targets.update({Path('examples', name): rules for name, (_, rules) in examples.items()})
        failures = []
        for rel, rules in targets.items():
            try:
                check_piece(cli, rel, rules)
            except (AssertionError, KeyError, TypeError, ValueError, subprocess.TimeoutExpired) as e:
                failures.append(f'{rel}: {str(e)[:2000]}')
        if failures:
            raise AssertionError('Acoustic qualification:\n' + '\n'.join(failures))
        if args.smoke:
            print('Smoke only: BMZ decision audio passed; public acoustics not qualified')
        else:
            print(f'Acoustic qualification passed: all {len(examples)} public pieces + BMZ decision')


if __name__ == '__main__':
    main()
