#!/usr/bin/env python3
"""Compare detached, unaligned stereo masters without publishing score data.

python3 tools/check-corpus-audio.py build/bmz ROOT --reference /path/to/reference-audio --jobs 4 --frames 24000
python3 tools/check-corpus-audio.py build/bmz FILE_OR_DIRECTORY --single --reference /path/to/reference-audio
python3 tools/check-corpus-audio.py --self-check

Requires NumPy and Bubblewrap. Only a successful native reference render admits
an input to BMZ. Input IDs are truncated SHA-256 of the relative path, as in
check-events.py. Single-source directory aliases are omitted from tree runs.
With --onset, only a silent pair with a later scheduled attack is retried.
The prefix summary counts first attempts. Totals and by_pass count each input
once, separating exact extensions from cold previews. The pcm summary splits
audible matches into identical float32 bits and matches within tolerance.
Use --busy to compare the window with the most simultaneous and successive
attacks, favoring the middle of the form on ties.
Use --release instead for a separate pass at the last scheduled note-off,
with 3/8 of the window left for decay where the form permits.
Use --exact with --only-from to replay a failed window from the beginning
without changing the requested samples or tolerances. This is not a preview.
Pass --packs to expose an existing local vault read-only on both sides.
With --builtin-vocals both engines use their own formant synthesizer, not
external singers. External plugins remain ineligible, also inside racks.
Use --failures to save all redacted failures, then --only-from REPORT with
the same root and window settings to rerun them. For heavy arrangements,
--timeout raises the per-engine deadline without shortening the audio window.
"""

import argparse
from collections import Counter
from concurrent.futures import FIRST_COMPLETED, ProcessPoolExecutor, wait
from contextlib import nullcontext
from dataclasses import dataclass, field
import hashlib
from itertools import islice
import json
import os
from pathlib import Path
import resource
import runpy
import shutil
import stat
import struct
import subprocess
import tempfile

import numpy as np


PROJECTS = runpy.run_path(str(Path(__file__).with_name('check-projects.py')))
AUDIO = runpy.run_path(str(Path(__file__).with_name('check-audio-compat.py')))
RATE, LIMITS = AUDIO['RATE'], AUDIO['LIMITS']
FAMILIES = {'default', 'patch', 'sampler', 'wind', 'string', 'studio', 'drums', 'voice', 'mixed'}
SKIPS = {3: ('rejected', 'reference.compile'), 5: ('unsupported', 'reference.external'),
         6: ('assets', 'reference.assets'), 7: ('unsupported', 'reference.no_renderable_part_or_form')}
FAILURES = ('differences', 'errors', 'timeouts')
COLUMNS = ('total', 'matched', 'no_signal', 'rejected', 'assets', 'unsupported', *FAILURES)
MAX_FRAMES = 10 * RATE - 1
MAX_REPORT = 4096
MAX_RECEIPT = 16 * 1024 * 1024
BLOCK = 256


@dataclass
class Result:
    status: str
    family: str = 'unclassified'
    reasons: list = field(default_factory=list)
    metrics: dict = field(default_factory=dict)
    mode: str = 'prefix'
    details: dict = field(default_factory=dict)
    matched_frames: int = 0
    bit_identical: bool = False


def compare(candidate, reference, family, *, details=False):
    """Measure full-channel edges and the original, unshifted common prefix."""
    result = Result('no_signal', family)
    n = min(len(candidate), len(reference))
    result.metrics['frames'] = abs(len(candidate) - len(reference))
    if len(candidate) != len(reference):
        result.reasons.append('frames')
    for index, channel in enumerate(('L.', 'R.')):
        a, b = (x[:, index].astype(np.float64) for x in (candidate, reference))
        left, right = AUDIO['levels'](a), AUDIO['levels'](b)
        if details:
            result.details[channel[0]] = dict(candidate=left, reference=right)
        if 'nonfinite' in left or 'nonfinite' in right:
            result.reasons.append(channel + 'nonfinite')
            continue
        if left['onset'] is None and right['onset'] is None:
            # A hard-panned signal can have one legitimately silent channel.
            continue
        result.status = 'matched'
        if left['onset'] is None or right['onset'] is None:
            result.reasons.append(channel + ('candidate_silent' if left['onset'] is None else 'reference_silent'))
        else:
            # release is exclusive; its delta equals the last active sample's delta.
            for edge in ('onset', 'release'):
                delta = abs(left[edge] - right[edge])
                result.metrics[channel + edge + '_frames'] = delta
                if delta > LIMITS['edge_frames']:
                    result.reasons.append(channel + edge)
        if not n:
            continue
        d = AUDIO['residual'](a[:n], b[:n])
        if details:
            result.details[channel[0]]['residual'] = d
        for key, limit in [('signed_peak', 'peak_error'), ('rms', 'rms_error'),
                           ('envelope_peak', 'envelope_error'), ('spectral_error', 'spectral_error')]:
            if d[key] is not None:
                value = abs(d[key])
                result.metrics[channel + limit] = value
                if value > LIMITS[limit]:
                    result.reasons.append(channel + limit)
        corr = d['correlation']
        if corr is not None:
            result.metrics[channel + 'correlation'] = corr
        # A one-frame or constant but identical pair has zero variance.
        if (corr is None and d['rms'] != 0) or (corr is not None and corr < LIMITS['correlation']):
            result.reasons.append(channel + 'correlation')
    if result.reasons:
        result.status = 'differences'
    elif result.status == 'matched':
        result.matched_frames = n
        result.bit_identical = np.array_equal(candidate.view(np.uint32), reference.view(np.uint32))
    return result


def unique(pairs):
    obj = dict(pairs)
    if len(obj) != len(pairs):
        raise ValueError
    return obj


def metadata(raw, requested, prefix=None, focus=None, exact=False):
    if len(raw) > MAX_REPORT:
        raise ValueError
    info = json.loads(raw, object_pairs_hook=unique)
    keys = {'family', 'frames', 'first_attack'}
    if focus:
        anchor = 'last_release' if focus == 'release' else 'busy_attack'
        keys.update((anchor, 'song_end'))
    if prefix is not None or focus:
        keys.update(('start', 'origin', 'preview'))
    if not isinstance(info, dict) or info.keys() != keys:
        raise ValueError
    frames, attack, family = info['frames'], info['first_attack'], info['family']
    if (type(frames) is not int or not 0 < frames <= MAX_FRAMES
            or not isinstance(family, str) or family not in FAMILIES
            or (attack is not None and (type(attack) is not int or not 0 <= attack < 1 << 64))):
        raise ValueError
    if focus:
        at, song_end = info[anchor], info['song_end']
        if type(at) is not int or type(song_end) is not int or not 0 <= at <= song_end < 1 << 64:
            raise ValueError
        if focus == 'busy' and (attack is None or not attack <= at < song_end):
            raise ValueError
        after = requested if focus == 'busy' else max(1, requested * 3 // 8)
        end = min(song_end, at + after)
        start = max(0, end - requested)
        if (type(info['start']) is not int or type(info['origin']) is not int
                or info['start'] != start or frames != end - start
                or info['preview'] is not (start != 0 and not exact)
                or info['origin'] != (0 if exact else max(0, start - RATE) // BLOCK * BLOCK)):
            raise ValueError
        return info
    if prefix is None:
        if frames > requested:
            raise ValueError
        return info
    start, origin, preview = info['start'], info['origin'], info['preview']
    if (family != prefix['family'] or attack is None or attack != prefix['first_attack']
            or attack < prefix['frames'] or type(start) is not int or type(origin) is not int
            or type(preview) is not bool):
        raise ValueError
    end = start + frames
    # The clipped end selects the output window. Exact replay changes only
    # how the engines reach it, never which samples were under comparison.
    late = end > MAX_FRAMES
    if (not attack < end <= attack + requested or end >= 1 << 64
            or preview != (late and not exact) or start != (attack if late else 0)
            or origin != (0 if exact else max(0, start - RATE) // BLOCK * BLOCK)):
        raise ValueError
    return info


def verify_receipt(raw, info):
    if len(raw) > MAX_RECEIPT:
        raise ValueError
    receipt = json.loads(raw, object_pairs_hook=unique)
    if not isinstance(receipt, dict) or receipt.get('preview') is not info['preview']:
        raise ValueError
    expected = dict(start=info['start'], end=info['start'] + info['frames'],
                    frames=info['frames'], pre_roll_origin=info['origin'])
    if any(type(receipt.get(k)) is not int or receipt[k] != v for k, v in expected.items()):
        raise ValueError


def limit_files(builtin_vocals):
    # Apply in the worker, not the reporting process. Both child processes
    # inherit the hard cap, including the oracle's anonymous stdout file.
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
    _, hard = resource.getrlimit(resource.RLIMIT_FSIZE)
    # A built-in vocal group is synthesized for the whole form even in a
    # short preview. Its temporary audio is larger than a bounded export.
    cap = (128 if builtin_vocals else 32) * 1024 * 1024
    if hard != resource.RLIM_INFINITY:
        cap = min(cap, hard)
    resource.setrlimit(resource.RLIMIT_FSIZE, (cap, cap))


def render(root, binary, path, frames, *, reference, packs, builtin_vocals, timeout, onset=None, focus=None, exact=False):
    # Keep the detached checker sandbox, but replace --json with the render
    # contract. Never share writable state, even between the two sides.
    args = PROJECTS['command'](root, binary, reference, packs, 'render')
    args.remove('--json')
    with tempfile.TemporaryDirectory(dir='/tmp') as scratch:
        boundary = args.index('--')
        args[boundary:boundary] = ['--bind', scratch, '/out', '--setenv', 'MZ_VOCAL_BACKEND', 'builtin',
                                   '--setenv', 'MZ_VOCAL_CACHE_MAX_BYTES', '0',
                                   '--setenv', 'BMZ_FORMANT_CACHE_MAX_BYTES', '0']
        start = 0 if reference or onset is None else onset['start']
        args.extend([Path('/scores') / path, '--sample-rate', str(RATE), '--block-size', str(BLOCK),
                     '--frames', f'{start}:{start + frames}'])
        if reference and focus:
            args.append('--' + focus)
        elif reference and onset is not None:
            args.append('--onset')
        if reference and exact:
            args.append('--exact')
        if reference and builtin_vocals:
            args.append('--builtin-vocals')
        if not reference:
            if onset is not None:
                args.append('--json')
                if onset['preview']:
                    args.append('--preview')
            args.extend(['--fresh', '--bit-depth', '32'])
        args.extend(['-o', '/out/check.wav'])
        if not reference:
            args.append('--no-daemon')
        capture = reference or onset is not None
        with (tempfile.TemporaryFile(dir=scratch) if capture else nullcontext(subprocess.DEVNULL)) as out:
            run = subprocess.run(args, stdin=subprocess.DEVNULL, stdout=out, stderr=subprocess.DEVNULL,
                                 timeout=timeout)
            if run.returncode:
                return run.returncode, None, None
            info = None
            if reference:
                out.seek(0)
                info = metadata(out.read(MAX_REPORT + 1), frames, onset, focus, exact)
            elif onset is not None:
                out.seek(0)
                verify_receipt(out.read(MAX_RECEIPT + 1), onset)
        wav = Path(scratch) / 'check.wav'
        output = wav.lstat()
        if not stat.S_ISREG(output.st_mode) or output.st_size > MAX_FRAMES * 8 + 65536:
            raise ValueError
        pcm = AUDIO['read_float'](wav)
        if reference and (len(pcm) != info['frames'] or not np.isfinite(pcm).all()):
            raise ValueError
        return 0, info, pcm


def later_attack(row, info):
    return (row.status == 'no_signal' and info['first_attack'] is not None
            and info['first_attack'] >= info.get('start', 0) + info['frames'])


def measure(root, path, opts, prefix=None):
    side = 'reference'
    row = Result('errors') if prefix is None else Result('errors', prefix['family'], mode='onset_error')
    if opts.focus:
        row.mode = opts.focus
    info = None
    try:
        code, info, expected = render(root, opts.reference, path, opts.frames, reference=True,
                                      packs=opts.packs, builtin_vocals=opts.builtin_vocals, onset=prefix,
                                      focus=opts.focus, timeout=opts.timeout, exact=opts.exact)
        if opts.focus == 'busy' and code == 9:
            return Result('unsupported', reasons=['reference.no_attack'], mode='busy'), None
        if opts.focus == 'release' and code == 8:
            return Result('unsupported', reasons=['reference.no_release'], mode='release'), None
        if prefix is not None and code == 7:
            # The prefix was valid, but no scheduled attack lies inside the form.
            return Result('no_signal', prefix['family'], ['no_signal.attack_outside_form']), None
        if prefix is None and code in SKIPS:
            status, reason = SKIPS[code]
            return Result(status, reasons=[reason], mode=row.mode), None
        if code:
            row.reasons.append('reference.exit')
            return row, None
        side, row.family = 'candidate', info['family']
        if opts.focus:
            row.mode = opts.focus + ('_preview' if info['preview'] else '')
        elif prefix is not None:
            row.mode = 'preview' if info['preview'] else 'exact'
        code, _, actual = render(root, opts.bmz, path, info['frames'], reference=False,
                                 packs=opts.packs, builtin_vocals=opts.builtin_vocals,
                                 timeout=opts.timeout, onset=info if prefix is not None or opts.focus else None)
        if code:
            row.reasons.append('candidate.rejected' if code == 3 else 'candidate.exit')
        else:
            measured = compare(actual, expected, row.family, details=opts.failures)
            measured.mode = row.mode
            row = measured
            if row.status == 'no_signal':
                if opts.focus:
                    row.reasons.append(f'no_signal.{opts.focus}_window')
                else:
                    reason = 'absent' if info['first_attack'] is None else 'later' if later_attack(row, info) else 'in_window'
                    row.reasons.append('no_signal.attack_' + reason)
    except subprocess.TimeoutExpired:
        row.status = 'timeouts'
        row.reasons.append(side + '.timeout')
    except OSError:
        row.reasons.append(side + '.io')
    except (ValueError, RecursionError, struct.error):
        row.reasons.append(side + '.invalid_output')
    if opts.failures and row.status in FAILURES and info is not None:
        row.details['window'] = dict(start=info.get('start', 0), origin=info.get('origin', 0),
                                     frames=info['frames'])
    else:
        row.details.clear()
    return row, info


def check(root, path, opts):
    row, prefix = measure(root, path, opts)
    if opts.onset and later_attack(row, prefix):
        row, _ = measure(root, path, opts, prefix)
    return row


def select_targets(targets, wanted=None):
    selected = {}
    for path, kind in targets:
        digest = hashlib.sha256(os.fsencode(path)).hexdigest()[:16]
        if wanted is not None and digest not in wanted:
            continue
        if digest in selected:
            raise ValueError
        selected[digest] = path, kind
    if wanted is not None and selected.keys() != wanted:
        raise ValueError
    return selected


def failing_hashes(report):
    failures, totals = report['failures_by_hash'], report['totals']
    if (not isinstance(failures, dict) or not failures or not isinstance(totals, dict)
            or any(type(totals[k]) is not int or totals[k] < 0 for k in FAILURES)
            or Counter(f['status'] for f in failures.values()) != Counter({k: totals[k] for k in FAILURES})
            or any(len(d) != 16 or any(c not in '0123456789abcdef' for c in d) for d in failures)):
        raise ValueError
    return set(failures)


def results(root, targets, opts):
    # Bound both live sandboxes and queued work. A timeout or bad export is
    # reported for its own input; it never frees a slot before the child exits.
    jobs = min(opts.jobs, len(targets))
    tasks = iter(targets.items())
    pending = {}
    with ProcessPoolExecutor(jobs, initializer=limit_files, initargs=(opts.builtin_vocals,)) as pool:
        while True:
            for digest, (path, kind) in islice(tasks, jobs - len(pending)):
                pending[pool.submit(check, root, path, opts)] = digest, kind
            if not pending:
                return
            done, _ = wait(pending, return_when=FIRST_COMPLETED)
            for future in done:
                digest, kind = pending.pop(future)
                yield digest, kind, future.result()


def summarize(rows, *, failures=False):
    totals = dict.fromkeys(COLUMNS, 0)
    prefix = totals.copy()
    passes = {mode: totals.copy() for mode in ('prefix', 'exact', 'preview', 'onset_error',
                                               'busy', 'busy_preview', 'release', 'release_preview')}
    failed = {}
    families, kinds, worst, examples = {}, {}, {}, {}
    reasons = Counter()
    pcm = dict(bit_identical=0, within_tolerance=0, matched_stereo_frames=0)
    for digest, kind, row in rows:
        if row.mode in ('prefix', 'exact', 'preview', 'onset_error'):
            prefix['total'] += 1
            prefix[row.status if row.mode == 'prefix' else 'no_signal'] += 1
        if row.status == 'matched':
            pcm['bit_identical' if row.bit_identical else 'within_tolerance'] += 1
            pcm['matched_stereo_frames'] += row.matched_frames
        for counts in (totals, passes[row.mode], families.setdefault(row.family, dict.fromkeys(COLUMNS, 0)),
                       kinds.setdefault(kind, dict.fromkeys(COLUMNS, 0))):
            counts['total'] += 1
            counts[row.status] += 1
        reasons.update(row.reasons)
        if row.status in FAILURES:
            if failures:
                failed[digest] = dict(status=row.status, family=row.family, kind=kind, mode=row.mode,
                                      reasons=row.reasons, metrics=row.metrics, details=row.details)
            # Stable, bounded samples; directories cannot displace file IDs.
            sample = examples.setdefault(kind, {})
            sample[digest] = row.reasons
            if len(sample) > 16:
                del sample[max(sample)]
        for name, value in row.metrics.items():
            current = worst.get(name)
            lower = name.endswith('.correlation')
            if (current is None or (value < current['value'] if lower else value > current['value'])
                    or (value == current['value'] and digest < current['hash'])):
                worst[name] = dict(value=value, hash=digest, family=row.family, kind=kind, mode=row.mode)
    report = dict(totals=totals, pcm=pcm, prefix=prefix, by_pass=passes, by_family=families, by_kind=kinds,
                  reasons=reasons, worst=worst, failure_examples_by_hash=examples)
    if failures:
        report['failures_by_hash'] = failed
    return report


def tree_targets(paths, skipped):
    # discover() includes each source and its immediate directory. Count only
    # direct sources, not subdirectories, when deciding whether to run both.
    parents = {path.parent for path in paths}
    files = [path for path in paths if path not in parents]
    targets = [(path, 'file') for path in files]
    for folder, count in Counter(path.parent for path in files).items():
        if count == 1:
            skipped['single_source_directories'] += 1
        else:
            targets.append((folder, 'directory'))
    return targets


def self_check():
    silent = np.zeros((1031, 2), dtype=np.float32)
    tone = silent.copy()
    tone[31:937, 0] = 0.4 * np.cos(np.arange(906) * 0.13)
    tone[31:937, 1] = 0.25 * np.cos(np.arange(906) * 0.07)

    def expect(actual, expected, status, reason=None):
        row = compare(actual, expected, 'default')
        if row.status != status or (reason and reason not in row.reasons):
            raise AssertionError((status, reason, row.status, row.reasons))
        return row

    matched = expect(tone, tone, 'matched')
    both_silent = expect(silent, silent, 'no_signal')
    adjacent = tone.copy()
    adjacent[320, 1] = np.nextafter(tone[320, 1], np.float32(1.0))
    close = expect(adjacent, tone, 'matched')
    zeros = tone.copy()
    zeros[0, 0] = -0.0
    negative_zero = expect(zeros, tone, 'matched')
    summary = summarize((str(i), 'file', row) for i, row in enumerate((matched, both_silent, close, negative_zero)))
    if summary['pcm'] != dict(bit_identical=1, within_tolerance=2, matched_stereo_frames=3 * len(tone)):
        raise AssertionError('bit identity confused with silence or numerical agreement')
    expect(tone[:1] + 0.5, tone[:1] + 0.5, 'matched')
    expect(np.roll(tone, 3, axis=0), tone, 'differences', 'L.onset')
    inverted = expect(-tone, tone, 'differences', 'R.correlation')
    expect(tone[:-1], tone, 'differences', 'frames')
    expect(tone, tone[:-1], 'differences', 'frames')
    early = tone.copy()
    early[750:] = 0
    expect(early, tone, 'differences', 'R.release')
    mono = tone.copy()
    mono[:, 0] = 0
    expect(mono, mono, 'matched')
    expect(mono, tone, 'differences', 'L.candidate_silent')
    expect(tone, mono, 'differences', 'L.reference_silent')
    expect(silent, tone, 'differences', 'R.candidate_silent')
    expect(tone, silent, 'differences', 'R.reference_silent')
    noisy = tone.copy()
    noisy[100:900] += np.random.default_rng(7).normal(0, 0.0002, (800, 2))
    expect(noisy, tone, 'differences', 'L.rms_error')
    noisy[19, 0] = np.nan
    expect(noisy, tone, 'differences', 'L.nonfinite')
    summary = summarize([('01', 'file', matched), ('02', 'directory', inverted)])
    if summary['worst']['L.correlation']['hash'] != '02' or summary['by_family']['default']['matched'] != 1:
        raise AssertionError('lost worst case or family count')
    skipped = Counter()
    targets = tree_targets(list(map(Path, ('.', 'a.mz', 'd', 'd/b.mz', 'd/c.mz'))), skipped)
    if [path for path, kind in targets if kind == 'directory'] != [Path('d')] or not skipped:
        raise AssertionError('directory alias counted or project lost')
    valid = dict(frames=30, family='patch', first_attack=49)
    if metadata(json.dumps(valid), 40) != valid:
        raise AssertionError('clipped window or later attack rejected')
    for change in (dict(frames=True), dict(frames=41), dict(first_attack=-1), dict(family='other'), dict(extra=0)):
        try:
            metadata(json.dumps(valid | change), 40)
        except ValueError:
            continue
        raise AssertionError('unsafe reference metadata accepted')

    def reject(fn, *args):
        try:
            fn(*args)
        except ValueError:
            return
        raise AssertionError('invalid onset window, receipt or selection accepted')

    prefix = dict(frames=24000, first_attack=456033, family='patch')
    preview = prefix | dict(start=456033, origin=407808, preview=True)
    exact = prefix | dict(start=0, origin=0, frames=479999, preview=False)
    for window in (exact, preview):
        metadata(json.dumps(window), 24000, prefix)
        receipt = dict(start=window['start'], end=window['start'] + window['frames'],
                       frames=window['frames'], pre_roll_origin=window['origin'], preview=window['preview'])
        verify_receipt(json.dumps(receipt), window)
        for field in ('start', 'end', 'frames', 'pre_roll_origin'):
            reject(verify_receipt, json.dumps(receipt | {field: receipt[field] + 1}), window)
        del receipt['pre_roll_origin']
        reject(verify_receipt, json.dumps(receipt), window)
    for change in (dict(origin=408033), dict(start=456032), dict(frames=24001), dict(preview=False),
                   dict(frames=23966), dict(first_attack=456034), dict(family='wind')):
        reject(metadata, json.dumps(preview | change), 24000, prefix)
    reject(metadata, json.dumps(exact | dict(frames=480000)), 24000, prefix)
    # A release may be the exact end of the form. Short pre-rolls must
    # start at zero; later ones align down to the reference block grid.
    release = dict(family='wind', first_attack=0, last_release=200017, song_end=201000,
                   start=177000, frames=24000, preview=True, origin=128768)
    for window in (release, release | dict(last_release=201000),
                   release | dict(last_release=20000, start=5000, origin=0),
                   release | dict(last_release=10000, start=0, frames=19000, origin=0, preview=False)):
        metadata(json.dumps(window), 24000, None, 'release')
    for change in (dict(start=177001), dict(last_release=201001), dict(last_release=True),
                   dict(frames=23999), dict(origin=129000), dict(preview=False)):
        reject(metadata, json.dumps(release | change), 24000, None, 'release')
    busy = dict(family='patch', first_attack=150, busy_attack=97331, song_end=185000,
                start=97331, frames=24000, preview=True, origin=49152)
    metadata(json.dumps(busy), 24000, None, 'busy')
    for window, opening, kind in ((busy, None, 'busy'), (release, None, 'release'), (preview, prefix, None)):
        replay = window | dict(preview=False, origin=0)
        metadata(json.dumps(replay), 24000, opening, kind, True)
        reject(metadata, json.dumps(window), 24000, opening, kind, True)
        reject(metadata, json.dumps(replay), 24000, opening, kind)
    metadata(json.dumps(busy | dict(busy_attack=184999, start=161000, origin=112896)), 24000, None, 'busy')
    for change in (dict(busy_attack=149), dict(busy_attack=185000), dict(first_attack=None),
                   dict(frames=24001), dict(origin=49331), dict(start=97000)):
        reject(metadata, json.dumps(busy | change), 24000, None, 'busy')
    released = summarize([('01', 'file', Result('matched', 'wind', mode='release_preview'))])
    if released['prefix']['total'] or released['by_pass']['release_preview']['matched'] != 1:
        raise AssertionError('release comparison counted as an opening')
    if (not later_attack(compare(silent, silent, 'default'), prefix)
            or later_attack(compare(tone, silent, 'default'), prefix)
            or later_attack(matched, prefix) or later_attack(Result('no_signal'), preview)
            or later_attack(Result('no_signal'), valid | dict(first_attack=1))):
        raise AssertionError('wrong onset retry gate')
    inverted.mode = 'preview'
    expanded = Result('matched', 'patch', mode='exact')
    failed = Result('timeouts', 'patch', mode='onset_error')
    ids = list(select_targets(targets))
    summary = summarize(zip(ids, ['file'] * 3, [inverted, expanded, failed]), failures=True)
    if (summary['totals']['total'] != 3 or summary['prefix']['no_signal'] != 3
            or summary['by_pass']['preview']['differences'] != 1 or summary['by_pass']['exact']['matched'] != 1
            or summary['by_pass']['onset_error']['timeouts'] != 1
            or select_targets(targets, failing_hashes(summary)).keys() != {ids[0], ids[2]}):
        raise AssertionError('double-counted or omitted an onset case')
    reject(select_targets, targets, {'0' * 16})
    del summary['failures_by_hash'][ids[0]]
    reject(failing_hashes, summary)


class PrivateParser(argparse.ArgumentParser):
    def error(self, message):
        self.exit(2, 'Invalid arguments or missing inputs; see --help.\n')


def main():
    parser = PrivateParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('bmz', type=Path, nargs='?')
    parser.add_argument('root', type=Path, nargs='?', help='score tree or one .mz file')
    parser.add_argument('--reference', type=Path, help='detached reference-audio executable')
    parser.add_argument('--jobs', type=int, default=4, help='concurrent input pairs (1..16)')
    parser.add_argument('--timeout', type=int, default=60, help='seconds per engine per window (1..600, default 60)')
    parser.add_argument('--frames', type=int, default=24000, help=f'window length, 1..{MAX_FRAMES} frames')
    parser.add_argument('--packs', type=Path, help='existing local pack vault, mounted read-only for both engines')
    parser.add_argument('--builtin-vocals', action='store_true', help='include vocals using only built-in formant voices')
    window = parser.add_mutually_exclusive_group()
    window.add_argument('--onset', action='store_true', help='retry silent prefixes with a later scheduled attack')
    window.add_argument('--busy', dest='focus', action='store_const', const='busy', help='compare the densest note-on window')
    window.add_argument('--release', dest='focus', action='store_const', const='release', help='compare the last scheduled note-off and its decay')
    parser.add_argument('--failures', action='store_true', help='include every failing hash, family and channel metrics')
    parser.add_argument('--only-from', type=Path, metavar='REPORT', help='recheck just the failures from a --failures report')
    parser.add_argument('--exact', action='store_true', help='exact replay of the selected failures, not a cold seek')
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument('--single', action='store_true', help='render the given directory itself or one .mz file')
    mode.add_argument('--self-check', action='store_true', help='synthetic PCM checks only; no binaries or scores')
    opts = parser.parse_args()
    if opts.self_check:
        self_check()
        print('Corpus audio comparison self-checks passed.')
        return 0
    if opts.exact and not (opts.only_from or opts.single):
        parser.error('select --only-from or --single before requesting exact history')
    if (not shutil.which('bwrap') or not 1 <= opts.jobs <= 16 or not 1 <= opts.frames <= MAX_FRAMES
            or not 1 <= opts.timeout <= 600
            or not opts.root or opts.root.is_symlink()
            or (opts.packs is not None and not opts.packs.is_dir())
            or any(not p or not p.is_file() or not os.access(p, os.X_OK) for p in (opts.bmz, opts.reference))):
        parser.error('invalid inputs')
    opts.bmz, opts.reference = opts.bmz.resolve(), opts.reference.resolve()
    if opts.packs is not None:
        opts.packs = opts.packs.resolve()
    root, skipped = opts.root.resolve(), Counter()
    if root.is_file() and root.name.endswith('.mz'):
        root, targets = root.parent, [(Path(root.name), 'file')]
    elif root.is_dir():
        if opts.single:
            targets = [(Path('.'), 'directory')]
        else:
            paths, skipped = PROJECTS['discover'](root, include_hidden=True)
            targets = tree_targets(paths, skipped)
    else:
        parser.error('invalid root')
    if not targets:
        parser.error('no sources')
    try:
        wanted = None
        if opts.only_from:
            if not opts.only_from.is_file():
                raise ValueError
            with opts.only_from.open('rb') as source:
                report = json.load(source, object_pairs_hook=unique)
                if (not isinstance(report, dict)
                        or any(report.get(mode, False) is not (opts.focus == mode) for mode in ('release', 'busy'))):
                    raise ValueError
                wanted = failing_hashes(report)
        selected = select_targets(targets, wanted)
    except (KeyError, TypeError, ValueError, RecursionError, OSError):
        raise SystemExit('Missing, ambiguous or incomplete failure selection; use --failures with the same root.') from None
    if wanted is not None:
        skipped['not_selected'] = len(targets) - len(selected)
    report = summarize(results(root, selected, opts), failures=opts.failures)
    report.update(rate=RATE, block_size=BLOCK, requested_frames=opts.frames, timeout=opts.timeout, onset=opts.onset,
                  release=opts.focus == 'release', busy=opts.focus == 'busy', packs=bool(opts.packs),
                  exact=opts.exact, patch_tuning=os.getenv('BMZ_PATCH_TUNING', 'smooth'),
                  builtin_vocals=opts.builtin_vocals, skipped=skipped, limits=LIMITS)
    print(json.dumps(report, sort_keys=True, indent=2, allow_nan=False))
    return int(any(report['totals'][status] for status in FAILURES))


if __name__ == '__main__':
    try:
        raise SystemExit(main())
    except (OSError, RuntimeError):
        raise SystemExit('Cannot inspect the corpus or run the sandbox.') from None
