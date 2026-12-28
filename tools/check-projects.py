"""Compare detached static checks without publishing score data.

python3 tools/check-projects.py build/bmz SCORES --reference /path/to/mz
python3 tools/check-projects.py --self-check

With a reference, 'differences' counts affected inputs and 'counts' gives
row multiplicities. Reference rejections are skipped. When reference assets are
missing, only rejection, availability and failed gates are comparable.
Without a reference, flag all rejections and failed checks.
"""

import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
from typing import NamedTuple


def discover(root, *, include_hidden=False):
    paths = []
    skipped = Counter()
    for directory, folders, files in os.walk(root, onerror=raise_error):
        folder = Path(directory)
        for child in folders.copy():
            if (not include_hidden and child.startswith('.')) or (folder / child).is_symlink():
                folders.remove(child)
                skipped['hidden or linked directories'] += 1
        sources = []
        for name in files:
            if not name.endswith('.mz'):
                continue
            path = folder / name
            if path.is_symlink() or not path.is_file():
                skipped['linked or special sources'] += 1
            else:
                sources.append(path.relative_to(root))
        if sources:
            paths.extend(sources)
            paths.append(folder.relative_to(root))
    return sorted(paths), skipped


def digest(path):
    return hashlib.sha256(os.fsencode(path)).hexdigest()[:16]


def only_failures(targets, report, skipped):
    """Select previously failing paths, never silently drop a stale hash."""
    def unique(items):
        obj = dict(items)
        if len(obj) != len(items):
            raise ValueError
        return obj

    try:
        if not report.is_file():
            raise ValueError
        with report.open('rb') as source:
            wanted = json.load(source, object_pairs_hook=unique)['targets_by_hash']
        if not isinstance(wanted, dict) or not wanted:
            raise ValueError
        selected = {}
        for path in targets:
            key = digest(path)
            if key in wanted:
                if key in selected:
                    raise ValueError
                selected[key] = path
        if selected.keys() != wanted.keys():
            raise ValueError
    except (OSError, KeyError, TypeError, ValueError, RecursionError):
        raise SystemExit('Missing, ambiguous or empty failure selection; use a report from the same root.') from None
    skipped['not_selected'] = len(targets) - len(selected)
    return list(selected.values())


def raise_error(error):
    raise error


def command(root, binary, reference, packs, action='check'):
    # Only the selected tree, one executable and system libraries are visible.
    # XDG state (including any extracted reference library) dies with this check.
    name = '/opt/mz' if reference else '/opt/bmz'
    args = ['bwrap', '--die-with-parent', '--unshare-all', '--new-session', '--clearenv',
            '--ro-bind', '/usr', '/usr', '--ro-bind', '/lib', '/lib', '--ro-bind-try', '/lib64', '/lib64',
            '--dev', '/dev', '--proc', '/proc', '--tmpfs', '/tmp', '--ro-bind', root, '/scores',
            '--ro-bind', binary, name, '--chdir', '/scores', '--setenv', 'LC_ALL', 'C.UTF-8',
            '--setenv', 'PATH', os.defpath, '--setenv', 'RAYON_NUM_THREADS', '1']
    for key in ('HOME', 'XDG_CACHE_HOME', 'XDG_CONFIG_HOME', 'XDG_DATA_HOME', 'XDG_RUNTIME_DIR'):
        path = '/tmp/' + key
        args.extend(['--perms', '0700', '--dir', path, '--setenv', key, path])
    if not reference and 'BMZ_PATCH_TUNING' in os.environ:
        args.extend(['--setenv', 'BMZ_PATCH_TUNING', os.environ['BMZ_PATCH_TUNING']])
    if packs:
        args.extend(['--ro-bind', packs, '/tmp/XDG_DATA_HOME/mz/packs'])
    args.extend(['--', name, action, '--json'])
    # mz eval runs in-process and, unlike check, has no daemon option.
    if reference and action == 'check':
        args.append('--no-daemon')
    return args


class Report(NamedTuple):
    state: str
    rows: Counter | None = None
    missing_assets: bool = False


SEVERITY = {'Failed': 'Fail', 'Warned': 'Warn', 'Unverified': 'Warn', 'Passed': 'Pass', 'Measured': 'Info'}
STATIC_GATES = {'assert', 'monophonic', 'range', 'sample.overrun', 'target.unresolved', 'zone_coverage',
                'prosody.max_phrase', 'prosody.stress_meter', 'prosody.consonant_cluster', 'prosody.syllable_coda'}


def parse_report(code, output):
    if code == 3:
        return Report('rejected')
    if code not in (0, 1):
        return Report('execution error')
    outcomes, states = Counter(), set()
    missing_assets = False
    try:
        rows = json.loads(output)
        if not isinstance(rows, list):
            raise ValueError
        for row in rows:
            gate, status = row['gate_id'], row['status']
            target = row.get('target', '')
            if (not isinstance(gate, str) or not gate or not isinstance(target, str)
                    or SEVERITY[status] != row['severity']):
                raise ValueError
            if status == 'Unverified':
                detail = row.get('detail')
                if gate == 'compile.W0350' or (isinstance(detail, dict) and
                        detail.get('Unevaluated') in ('SfzUnreadable', 'SampleUnreadable')):
                    missing_assets = True
            # Compare diagnostics by code, independent of file/line formatting.
            # For rules keep targets private but distinguish swapped track outcomes.
            outcomes[status, gate, '' if gate.startswith('compile.') else target] += 1
            states.add(status)
        if ('Failed' in states) != bool(code):
            raise ValueError
    except (ValueError, TypeError, KeyError, RecursionError):
        return Report('invalid report')
    state = ('failed gate' if code else 'unverified' if 'Unverified' in states else
             'warned' if 'Warned' in states else 'clean')
    return Report(state, outcomes, missing_assets)


def check(args, path):
    try:
        run = subprocess.run([*args, './' + str(path)], stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                             stderr=subprocess.DEVNULL, timeout=60)
    except subprocess.TimeoutExpired:
        return Report('timeout')
    return parse_report(run.returncode, run.stdout)


def compare(actual, expected):
    if expected and expected.rows is None:
        return Counter({'reference.' + expected.state: 1})
    if actual.state == 'rejected':
        return Counter({'only BMZ rejected' if expected else 'rejected': 1})
    if actual.rows is None:
        return Counter({'bmz.' + actual.state: 1})
    if not expected:
        return Counter({'failed gate': 1}) if actual.state == 'failed gate' else Counter()

    result = Counter()
    if actual.rows == expected.rows:
        if actual.missing_assets != expected.missing_assets:
            result['different asset availability'] += 1
        return result
    if expected.missing_assets and not actual.missing_assets:
        result['missing unverified status'] += 1
    for direction, left, right in (('missing', expected, actual), ('extra', actual, expected)):
        for (status, gate, _), n in (left.rows - right.rows).items():
            if expected.missing_assets and status != 'Failed':
                continue
            # Never publish a raw identifier, even from malformed or future reports.
            label = gate if gate in STATIC_GATES or re.fullmatch(r'compile\.[WE][0-9]{4}', gate) else 'other'
            result[f'{direction}.{status}.{label}'] += n
    return result


def category(key):
    if key.startswith(('reference.', 'bmz.')):
        return 'could not compare'
    if not key.startswith(('missing.', 'extra.')):
        return key
    direction, status, _ = key.split('.', 2)
    if status == 'Warned':
        return direction + ' warnings'
    if status == 'Unverified':
        return direction + ' unverified status'
    return 'different ' + status.lower() + ' gates'


def summarize(root, targets, results, skipped, reference, details):
    states, failures = {}, {}
    affected, counts = Counter(), Counter()
    failed = matched = 0
    for path, (actual, expected) in zip(targets, results, strict=True):
        if expected and expected.state == 'rejected':
            skipped['reference rejected'] += 1
            continue
        if actual:
            role = 'revision' if 'revisions' in path.parts else 'current'
            role += ' files' if (root / path).is_file() else ' directories'
            states.setdefault(role, Counter())[actual.state] += 1
        delta = compare(actual, expected)
        if delta:
            failed += 1
            affected.update({category(key) for key in delta})
            counts.update(delta)
            if details:
                failures[digest(path)] = delta
        elif expected and expected.missing_assets:
            skipped['reference assets unavailable'] += 1
        else:
            matched += 1
    summary = {'targets': len(targets), 'bmz': states, 'skipped': skipped, 'failed': failed,
               'differences' if reference else 'failures': affected}
    if reference:
        summary.update(matched=matched, counts=counts)
    if details:
        summary['targets_by_hash'] = failures
    return summary


def self_check():
    from tempfile import TemporaryDirectory

    def report(*rows, code=0):
        return parse_report(code, json.dumps(rows))

    lane = dict(gate_id='compile.W0351', target='private.mz:12', status='Warned', severity='Warn')
    switch = dict(lane, gate_id='compile.W0352')
    invalid = dict(lane, gate_id='compile.E0500', status='Failed', severity='Fail')
    missing = dict(lane, gate_id='compile.W0350', status='Unverified')
    empty = dict(missing, gate_id='range', detail={'Unevaluated': 'NoNotes'})
    passing = dict(empty, status='Passed', severity='Pass', detail=None)
    failing = dict(passing, status='Failed', severity='Fail')
    if compare(report(switch, dict(lane, target='/scores/private.mz')), report(lane, switch)):
        raise AssertionError('diagnostic target formatting or row order affected comparison')
    if compare(report(switch, empty), report(lane, lane, empty)) != {
            'missing.Warned.compile.W0351': 2, 'extra.Warned.compile.W0352': 1}:
        raise AssertionError('an unrelated unverified gate masked a warning substitution')
    if compare(report(invalid, code=1), report(invalid, invalid, lane, code=1)) != {
            'missing.Failed.compile.E0500': 1, 'missing.Warned.compile.W0351': 1}:
        raise AssertionError('failed checks masked diagnostic multiplicity')
    swapped = compare(report(failing, dict(passing, target='other'), code=1),
                      report(passing, dict(failing, target='other'), code=1))
    if swapped['missing.Failed.range'] != 1 or swapped['extra.Passed.range'] != 1:
        raise AssertionError('swapped rule outcomes cancelled across tracks')
    unavailable = report(missing, lane)
    sampler = dict(empty, gate_id='sample.overrun', detail={'Unevaluated': 'NotZoneSampler'})
    unreadable = dict(sampler, detail={'Unevaluated': 'SampleUnreadable'})
    if not compare(report(unreadable), report(sampler)):
        raise AssertionError('matching unverified statuses masked an unavailable sample')
    if (compare(report(missing), unavailable)
            or not compare(report(empty), unavailable)
            or not compare(report(missing, invalid, code=1), unavailable)
            or not compare(report(missing), report())
            or not report(dict(empty, detail={'Unevaluated': 'SampleUnreadable'})).missing_assets):
        raise AssertionError('asset skips obscured availability or failed gates')
    rejected = parse_report(3, b'')
    if (not compare(rejected, report()) or not compare(rejected, None) or compare(report(lane), None)
            or not compare(report(invalid, code=1), None)):
        raise AssertionError('incorrect rejection or standalone check verdict')
    for bad in (report(invalid), report(lane, code=1), report(dict(lane, severity='Pass')),
                report(dict(lane, gate_id=[])), parse_report(0, b'not JSON')):
        if bad.state != 'invalid report' or not compare(None, bad):
            raise AssertionError('malformed report counted as a comparison')

    with TemporaryDirectory() as folder:
        root = Path(folder)
        (root / 'revisions').mkdir()
        (root / 'revisions/private.mz').touch()
        (root / 'private.mz').touch()
        targets, skipped = discover(root)
        hidden = dict(lane, gate_id='compile.W0352.private', detail={'Diagnostic': {'message': 'private'}})
        results = [(report(), report(lane, lane, switch)), (report(switch), report(lane, switch, hidden)),
                   (None, rejected), (report(missing), unavailable)]
        summary = summarize(root, targets, results, skipped, True, True)
        if (summary['failed'] != 2 or summary['differences'] != {'missing warnings': 2}
                or summary['counts'] != {'missing.Warned.compile.W0351': 3, 'missing.Warned.compile.W0352': 1,
                                         'missing.Warned.other': 1}
                or summary['skipped'] != {'reference rejected': 1, 'reference assets unavailable': 1}
                or 'private' in json.dumps(summary)):
            raise AssertionError('incorrect counts, skips or report redaction')
        selection = root / 'summary.json'
        selection.write_text(json.dumps(summary))
        if only_failures(targets, selection, Counter()) != targets[:2]:
            raise AssertionError('cannot replay the failed file and directory')


class PrivateParser(argparse.ArgumentParser):
    def error(self, message):
        self.exit(2, 'Invalid arguments or missing inputs; see --help.\n')


def main():
    parser = PrivateParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('bmz', type=Path, nargs='?')
    parser.add_argument('root', type=Path, nargs='?', help='score tree or one .mz file')
    parser.add_argument('--reference', type=Path, help='optional original mz executable')
    parser.add_argument('--packs', type=Path, help='mount this existing sample vault read-only')
    parser.add_argument('--jobs', type=int, default=4)
    parser.add_argument('--single', action='store_true', help='check the directory itself, not its descendants')
    parser.add_argument('--include-hidden', action='store_true', help='also descend into hidden directories')
    parser.add_argument('--failures', action='store_true', help='include failure details keyed by relative path hash')
    parser.add_argument('--only-from', type=Path, metavar='REPORT', help='recheck failures from a --failures report')
    parser.add_argument('--self-check', action='store_true', help='synthetic report checks only; no executables needed')
    opts = parser.parse_args()
    if opts.self_check:
        self_check()
        print('Static check comparison self-checks passed.')
        return 0
    if (not shutil.which('bwrap') or opts.jobs < 1 or not opts.root or opts.root.is_symlink()
            or not opts.bmz or any(not p.is_file() or not os.access(p, os.X_OK)
                                   for p in (opts.bmz, opts.reference) if p is not None)
            or (opts.packs and not opts.packs.is_dir())):
        parser.error('invalid inputs')
    root = opts.root.resolve()
    if root.is_file() and root.name.endswith('.mz'):
        root, targets, skipped = root.parent, [Path(root.name)], Counter()
    elif root.is_dir():
        if opts.single:
            targets, skipped = [Path('.')], Counter()
        else:
            targets, skipped = discover(root, include_hidden=opts.include_hidden)
    else:
        parser.error('invalid root')
    if not targets:
        parser.error('no .mz sources found')
    if opts.only_from:
        targets = only_failures(targets, opts.only_from, skipped)
    packs = opts.packs.resolve() if opts.packs else None
    bmz = command(root, opts.bmz.resolve(), False, packs)
    ref = command(root, opts.reference.resolve(), True, packs) if opts.reference else None

    def run_pair(path):
        expected = check(ref, path) if ref else None
        if expected and expected.rows is None:
            return None, expected
        return check(bmz, path), expected

    with ThreadPoolExecutor(min(opts.jobs, len(targets))) as workers:
        summary = summarize(root, targets, workers.map(run_pair, targets), skipped, bool(ref), opts.failures)
    print(json.dumps(summary, indent=2, sort_keys=True))
    return int(bool(summary['failed']))


if __name__ == '__main__':
    try:
        raise SystemExit(main())
    except (OSError, RuntimeError):
        raise SystemExit('Cannot inspect the local corpus or run the sandbox.') from None
