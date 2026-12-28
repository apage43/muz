#!/usr/bin/env python3
"""Compare pre-plugin event schedules without printing score data.

python3 tools/check-schedule.py build/bmz scores --reference /path/to/oracle --jobs 6
python3 tools/check-schedule.py build/bmz --reference /path/to/oracle --probes
python3 tools/check-schedule.py --self-check

For runpy callers, compare(bmz, reference) returns a Counter of fixed reason
codes. Its .first attribute (also returned by first_difference(bmz, reference))
identifies the first difference by node hash and zero-based stream index. No
paths, authored names, IDs, unsupported strings or payload values are returned.
"""

import argparse
from collections import Counter
from concurrent.futures import ProcessPoolExecutor
from copy import deepcopy
from itertools import repeat, zip_longest
import json
from math import isfinite
import os
from pathlib import Path
import runpy
import shutil
from struct import Struct
import subprocess
import tempfile


PROJECTS = runpy.run_path(str(Path(__file__).with_name('check-projects.py')))
HEADER = ('sample_rate', 'block_size', 'start_frame', 'end_frame')
DEFAULT = (48_000, 256, 0, 0)
F32 = Struct('!f')
# muz_types::GestureKind. Only these field and variant names may enter diagnostics.
FIELDS = {
    'NoteOn': ('voice_slot', 'voicing_id', 'tone_id', 'pitch_midi', 'velocity'),
    'NoteGlide': ('voice_slot', 'voicing_id', 'tone_id', 'predecessor_tone_id',
                  'target_pitch_midi', 'glide_frames', 'velocity'),
    'NoteOff': ('voice_slot', 'tone_id', 'release_velocity'),
    'VoiceExpression': ('voice_slot', 'param', 'value'),
    'VoiceExpressionRamp': ('voice_slot', 'param', 'target', 'duration_frames'),
    'StringTechniqueSet': ('tone_id', 'technique'),
    'StringLaneRamp': ('target', 'param', 'value', 'duration_frames'),
    'StringBowTurn': ('tone_id', 'direction'),
    'ParamSet': ('param', 'value'),
    'ParamLinearRamp': ('param', 'target', 'duration_frames'),
    'ControlChange': ('cc', 'value'),
    'PitchBend': ('semitones',),
    'Keyswitch': ('key',),
}
WIDTHS = {'cc': 8, 'key': 8, 'voice_slot': 16, 'param': 16,
          'duration_frames': 32, 'glide_frames': 32, 'tone_id': 64, 'voicing_id': 64,
          'predecessor_tone_id': 64}
TECHNIQUE = {'stroke', 'bow_dir', 'contact_zone', 'string_constraint', 'harmonic',
             'vibrato_mode', 'mute', 'bow_span_id'}


digest = PROJECTS['digest']


def unsigned(value, bits):
    if type(value) is not int or not 0 <= value < 1 << bits:
        raise ValueError
    return value


def string_target(value):
    if value == 'AllPlayers':
        return value
    if not isinstance(value, dict) or len(value) != 1:
        raise ValueError
    tag, target = next(iter(value.items()))
    if tag in ('Tone', 'ToneExpression'):
        return tag, unsigned(target, 64)
    if tag == 'Player':
        return tag, unsigned(target, 16)
    if tag == 'String' and isinstance(target, dict) and target.keys() == {'player', 'string'}:
        return tag, unsigned(target['player'], 16), unsigned(target['string'], 8)
    raise ValueError


def field_value(kind, name, value):
    if name in WIDTHS:
        return unsigned(value, WIDTHS[name])
    if kind == 'StringLaneRamp' and name == 'target':
        return string_target(value)
    if name == 'technique':
        if not isinstance(value, dict) or value.keys() != TECHNIQUE:
            raise ValueError
        unsigned(value['bow_span_id'], 32)
        return value
    if name == 'direction':
        if value not in ('Auto', 'Down', 'Up', 'Retake'):
            raise ValueError
        return value
    if type(value) not in (int, float) or not isfinite(value):
        raise ValueError
    # Pitch is f64. Every other scalar is a Rust f32: compare after exactly
    # one rounding, not by a tolerance that can hide an adjacent float.
    return value if name in ('pitch_midi', 'target_pitch_midi') else F32.pack(value)


def header(report, side):
    keys = {*HEADER, 'nodes', 'unsupported'}
    if side == 'bmz':
        keys.update(('unbounded', 'has_events'))
    if not isinstance(report, dict) or report.keys() != keys:
        raise ValueError
    rate, block, start, end = (report[key] for key in HEADER)
    if not unsigned(rate, 32) or not unsigned(block, 32):
        raise ValueError
    unsigned(start, 64)
    unsigned(end, 64)
    if side == 'bmz':
        if type(report['unbounded']) is not bool or type(report['has_events']) is not bool:
            raise ValueError
        # The detached oracle still uses 0:0 for the request. Compare that
        # separately from the effective end, checked against the rows below.
        if report['unbounded']:
            end = 0
        elif not end:
            raise ValueError
    if start >= end and (start or end):
        raise ValueError
    nodes, unsupported = report['nodes'], report['unsupported']
    if not isinstance(nodes, dict) or not all(isinstance(k, str) and k for k in nodes):
        raise ValueError
    if not isinstance(unsupported, list) or not all(isinstance(s, str) for s in unsupported):
        raise ValueError
    return rate, block, start, end


class Differences(Counter):
    def __init__(self):
        super().__init__()
        self.first = None
        self.totals = {'bmz': Counter(), 'reference': Counter()}
        self.at_start = Counter()
        self.after_last = 0

    def add(self, reason, node=None, index=None, actual=None, expected=None, count=1):
        self[reason] += count
        if self.first is None:
            self.first = {'reason': reason}
            if node is not None:
                self.first['node_hash'] = digest(node)
            if index is not None:
                self.first.update(index=index, actual_kind=actual, reference_kind=expected)


def events(rows, settings, differences, side, node):
    _, block, start, end = settings
    previous = start
    if not isinstance(rows, list) or not rows:
        differences.add(side + '.invalid_stream', node)
        return
    totals = differences.totals[side]
    for i, row in enumerate(rows):
        try:
            if not isinstance(row, list) or len(row) != 3:
                raise ValueError
            frame, offset, tagged = row
            unsigned(frame, 64)
            unsigned(offset, 32)
            if not isinstance(tagged, dict) or len(tagged) != 1:
                raise ValueError
            kind, payload = next(iter(tagged.items()))
            fields = FIELDS[kind]
            if not isinstance(payload, dict) or len(payload) != len(fields):
                raise ValueError
            values = tuple(field_value(kind, name, payload[name]) for name in fields)
        except (KeyError, ValueError, TypeError, OverflowError):
            differences.add(side + '.invalid_event', node, i)
            return
        if frame < start or (end and frame >= end):
            differences.add(side + '.outside_range', node, i)
        if frame < previous:
            differences.add(side + '.frame_order', node, i)
        if offset != (frame - start) % block:
            differences.add(side + '.invalid_offset', node, i)
        previous = frame
        totals[kind] += 1
        if side == 'reference' and frame == start:
            differences.at_start[kind] += 1
        if side == 'bmz' and not end:
            duration = payload.get('duration_frames', payload.get('glide_frames', 0))
            differences.after_last = max(differences.after_last, frame + duration + 1)
        yield frame, offset, kind, values


def compare(bmz, reference, *, requested=None):
    """Compare decoded reports in stream order, without modifying either input."""
    d = Differences()
    settings = {}
    for side, report in (('bmz', bmz), ('reference', reference)):
        try:
            settings[side] = header(report, side)
        except ValueError:
            d.add(side + '.invalid_report')
            continue
        if requested is not None and settings[side] != requested:
            d.add(side + '.wrong_request')
        if report['unsupported']:
            d.add(side + '.unsupported', count=len(report['unsupported']))
    if len(settings) != 2:
        return d
    for key, actual, expected in zip(HEADER, settings['bmz'], settings['reference']):
        if actual != expected:
            d.add('header.' + key)
    if Counter(bmz['unsupported']) != Counter(reference['unsupported']):
        d.add('unsupported.different')
    left, right = bmz['nodes'], reference['nodes']
    if bmz['has_events'] != bool(left):
        d.add('bmz.has_events')
    for node in sorted(left.keys() | right.keys()):
        if node not in left or node not in right:
            d.add('node.missing' if node not in left else 'node.extra', node)
        a = events(left[node], settings['bmz'], d, 'bmz', node) if node in left else ()
        b = events(right[node], settings['reference'], d, 'reference', node) if node in right else ()
        for i, (x, y) in enumerate(zip_longest(a, b)):
            if x is None or y is None:
                d.add('event.missing' if x is None else 'event.extra', node, i,
                      x and x[2], y and y[2])
                continue
            if x == y:
                continue
            actual, expected = x[2], y[2]
            if x[0] != y[0]:
                d.add('event.frame', node, i, actual, expected)
            if x[1] != y[1]:
                d.add('event.offset', node, i, actual, expected)
            if actual != expected:
                d.add('event.kind', node, i, actual, expected)
                continue
            for field, p, q in zip(FIELDS[actual], x[3], y[3]):
                if p != q:
                    d.add(actual + '.' + field, node, i, actual, expected)
    if bmz['unbounded'] and bmz['end_frame'] != d.after_last:
        d.add('bmz.effective_end')
    return d


def first_difference(bmz, reference):
    return compare(bmz, reference).first


def unique_object(pairs):
    result = dict(pairs)
    if len(result) != len(pairs):
        raise ValueError
    return result


def evaluate(command, path, settings):
    rate, block, start, end = settings
    args = [*command, '--events', '--sample-rate', str(rate), '--block-size', str(block)]
    if end:
        args.extend(['--frames', f'{start}:{end}'])
    try:
        result = subprocess.run([*args, './' + str(path)], stdin=subprocess.DEVNULL,
                                stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=60)
    except subprocess.TimeoutExpired:
        return 'timeout', None
    except OSError:
        return 'sandbox_error', None
    if result.returncode:
        return ('rejected' if result.returncode == 3 else 'execution_error'), None
    try:
        report = json.loads(result.stdout, object_pairs_hook=unique_object)
    except (ValueError, RecursionError):
        return 'invalid_json', None
    return None, report


def check(task, bmz, reference):
    path, settings, required = task
    error, expected = evaluate(reference, path, settings)
    if error == 'rejected' and required is None:
        return None
    side = 'reference'
    if not error:
        side = 'bmz'
        error, actual = evaluate(bmz, path, settings)
    if error:
        return {side + '.' + error: 1}, {}
    try:
        d = compare(actual, expected, requested=settings)
        if required is not None:
            # A rejected fixture, two empty reports or a missing chase cannot
            # accidentally turn into a passing qualification.
            all_kinds, initial = required
            for kind in all_kinds - d.totals['reference'].keys():
                d.add('probe.missing.' + kind)
            for kind in initial - d.at_start.keys():
                d.add('probe.initial.' + kind)
        return dict(d), d.totals
    except (ValueError, TypeError, KeyError, ArithmeticError, RecursionError):
        # No report text or user-supplied dictionary keys cross the process boundary.
        return {'invalid_report': 1}, {}


# These are score-level device declarations, never plugin instances. Layering
# the same expression onto a patch gives the sampled and ramped projections.
PRELUDE = '''piece schedule
meter 4/4
tempo 120bpm
form a:1
tail 0s
'''
HOSTED = PRELUDE + '''part line in a : Poly {
  score { | c4:q@ks(24)@cc(1,50%)@bend(-2st) c4:q@cc(1,75%)@bend(1st) [e4 g4]:q r:q | }
  with gate(100%)
}
part shape in a : Poly = note(C4, 4beats, gate = 0.75).express({ pressure: 0.25, volume: [[0, 0.25], [0.5, 0.9], [1, 0.5]] })
track switches = line -> clap("probe") -> master
track curves = shape -> vst3("probe") -> master
track sampled = shape -> synth.studio() -> master
'''
GLIDE = PRELUDE + '''part line in a : MonoLegato {
  score { | c4~>g4:h.@glide(500ms) r:q | }
}
track slides = line -> clap("probe") -> master
track legato = line -> vst3("probe", legato_notes = true) -> master
'''
AUTOMATION = PRELUDE + '''part line in a : Poly { score { | c4:w | } }
patch volume(level: Ratio = 20%, trim: Ratio = 50%) : Fx {
  out stereo(audio.in_l * level * trim, audio.in_r * level * trim)
}
track feed = line -> synth.studio() -> wet
bus wet = [volume().id("gain")] -> master
automate wet.gain.level = curve([[0beats, 10%], [1beats, 90%], [3beats, 25%]], "linear")
automate wet.gain.trim = curve([[0beats, 25%], [1beats, 75%], [2beats, 50%]], "step")
'''
STRINGS = PRELUDE.replace('120bpm', 'ramp(160bpm -> 97bpm)') + '''part lead in a : Poly {
  score { | g4:h a4:h | }
  with vibrato(5Hz, 20c, 30ms)
}
track synth_layer = lead -> synth.studio() -> master
track bow_layer = lead -> synth.string_instrument() -> master
'''


DEFAULT_VOICES = PRELUDE + '''part first in a : Mono { score { | c4:h@bend(1st) g4:h@bend(0st) | } }
part last in a : Poly { score { | e4:w | } }
bus master = [fx.gain(-6dB)]
'''
MUTES = PRELUDE + '''part line in a : Poly { score { | c4:w | } }
track muted = line -> synth.studio() -> master
mute muted during window(0.25beats, 0.5beats, ramp = 0.025beats, floor = -12dB)
mute muted during window(1beats, 2beats, ramp = 0beats, silent = true)
'''
UNRESOLVED = PRELUDE + '''part line in a : Poly = note(C4, 4beats).express({unassigned: 0.75})
track host = line -> clap("probe") -> master
automate host.instrument.zeta = curve([[0beats, 0.25], [1beats, 0.5]], "smooth")
automate host.instrument.alpha = curve([[0beats, 0.75], [1beats, 0.125]], "smooth")
'''
JOINED = PRELUDE + '''part line in a : Poly = note(C4, 4beats).express({
  tuning: [[0.25, 0.2], [1, 0.8], [0, -0.4], [0.25, 0.6], [0.75, 1]]
})
track steps = line -> synth.studio() -> master
track ramps = line -> synth.woodwind() -> master
'''
# A one-ULP difference at the score layer otherwise disappears when the
# expression is narrowed to f32. Procedural seed functions amplify it too.
SCALAR = PRELUDE + '''part line in a : Poly = note(C4, 4beats).express({
  tuning: (sin(123.59) + 0.8761838081159733) * 1000000000000000,
  pressure: 0.5 + (cos(145186.613515) - 0.4970314133011553) * 1000000000000000,
  volume: 0.5 + (ln(21.3456) - 3.060845629442405) * 1000000000000000
})
track keys = line -> synth.studio() -> master
'''
HELD_TEMPO = PRELUDE.replace('120bpm', 'ramp(60bpm -> 120bpm)') + '''part line {
  score { | c4:h d4:h@fermata | }
}
track keys = line -> synth.studio() -> master
'''


def probes(root):
    controls = {'Keyswitch', 'ControlChange', 'PitchBend', 'NoteOn', 'VoiceExpression', 'VoiceExpressionRamp'}
    parameters = {'ParamSet', 'ParamLinearRamp'}
    for name, score, required, initial in (
            ('hosted', HOSTED, controls | {'NoteOff'}, controls),
            ('defaults', DEFAULT_VOICES, {'NoteOn', 'NoteOff', 'PitchBend'}, {'NoteOn', 'PitchBend'}),
            ('mute', MUTES, parameters | {'NoteOn', 'NoteOff'}, {'NoteOn', 'ParamSet'}),
            ('automation', AUTOMATION, parameters | {'NoteOn', 'NoteOff'}, parameters),
            ('unresolved', UNRESOLVED, parameters | {'NoteOn', 'NoteOff'}, {'NoteOn', 'ParamSet'}),
            ('joined', JOINED, {'NoteOn', 'VoiceExpression', 'VoiceExpressionRamp'}, {'NoteOn', 'VoiceExpression'}),
            ('scalar', SCALAR, {'NoteOn', 'VoiceExpression'}, {'NoteOn', 'VoiceExpression'}),
            ('hold', HELD_TEMPO, {'NoteOn', 'NoteOff'}, {'NoteOn'}),
            ('glide', GLIDE, {'NoteOn', 'NoteGlide', 'NoteOff'}, {'NoteOn', 'NoteGlide'}),
            ('strings', STRINGS, {'NoteOn', 'NoteOff', 'StringTechniqueSet'}, {'NoteOn', 'StringTechniqueSet'})):
        path = Path(name + '.mz')
        (root / path).write_text(score)
        for rate, block in ((8_000, 127), (44_100, 441), (48_000, 256)):
            yield path, (rate, block, 0, 0), (required, set())
            # The dotted half-note's glide starts 0.75 s in. Seek inside it,
            # or inside the first beat of the other examples, off block grid.
            start = rate + 1 if name == 'glide' else rate // 4 + 1
            yield path, (rate, block, start, start + rate // 2), (set(), initial)
        if name in ('hosted', 'automation'):
            # Just before, and exactly on, an attack/parameter boundary.
            yield path, (48_000, 128, 23_999, 24_000), (set(), initial)
            yield path, (48_000, 128, 24_000, 24_001), (set(), initial)


def run(opts, root, tasks, skipped):
    bmz = PROJECTS['command'](root, opts.bmz.resolve(), False, None, 'eval')
    reference = PROJECTS['command'](root, opts.reference.resolve(), True, None, 'eval')
    totals = {'bmz': Counter(), 'reference': Counter()}
    reasons, failures = Counter(), {}
    matched = failed = 0
    with ProcessPoolExecutor(min(opts.jobs, len(tasks))) as workers:
        for task, result in zip(tasks, workers.map(check, tasks, repeat(bmz), repeat(reference))):
            if result is None:
                skipped['reference rejected'] += 1
                continue
            differences, counts = result
            for side, kinds in counts.items():
                totals[side].update(kinds)
            if not differences:
                matched += 1
                continue
            failed += 1
            reasons.update(differences)
            failures.setdefault(digest(task[0]), Counter()).update(differences)
    print(json.dumps({'targets': len(tasks), 'matched': matched, 'failed': failed, 'skipped': skipped,
                      'patch_tuning': os.getenv('BMZ_PATCH_TUNING', 'smooth'),
                      'events': totals, 'counts': reasons, 'targets_by_hash': failures},
                     sort_keys=True, indent=2))
    return int(bool(failed))


def self_check():
    # The first two tones form a chord. The second continues, then releases
    # after the first. The seek and the block origin are both nonzero.
    def sample(a, b, c, group, velocity):
        rows = []

        def add(at, kind, **fields):
            rows.append([at, (at - 111) % 7, {kind: fields}])

        add(111, 'ControlChange', cc=1, value=0.5)
        add(111, 'PitchBend', semitones=-0.5)
        add(111, 'ParamSet', param=3, value=0.25)
        add(111, 'ParamLinearRamp', param=3, target=0.75, duration_frames=31)
        add(111, 'StringLaneRamp', target={'ToneExpression': b}, param=2, value=0.9, duration_frames=10)
        add(111, 'NoteOn', voice_slot=0, voicing_id=group, tone_id=a, pitch_midi=60.0, velocity=velocity)
        add(111, 'NoteOn', voice_slot=1, voicing_id=group, tone_id=b, pitch_midi=64.0, velocity=0.7)
        add(111, 'VoiceExpression', voice_slot=1, param=0, value=0.4)
        add(111, 'VoiceExpressionRamp', voice_slot=1, param=0, target=0.8, duration_frames=7)
        add(118, 'NoteGlide', voice_slot=1, voicing_id=group + 1, tone_id=c, predecessor_tone_id=b,
            target_pitch_midi=65.0, glide_frames=10, velocity=0.9)
        add(126, 'NoteOff', voice_slot=0, tone_id=a, release_velocity=0.0)
        add(152, 'NoteOff', voice_slot=1, tone_id=c, release_velocity=0.0)
        return dict(sample_rate=44_100, block_size=7, start_frame=111, end_frame=153,
                    unbounded=False, has_events=True, nodes={'private.instrument': rows}, unsupported=[])

    bmz = sample(200, 90, 76, 321, 0.700000001)
    ref = sample(200, 90, 76, 321, 0.7)
    del ref['unbounded'], ref['has_events']
    before = deepcopy((bmz, ref))
    if compare(bmz, ref) or (bmz, ref) != before or first_difference(bmz, ref) is not None:
        raise AssertionError('literal identity or f32 rounding')
    # A globally consistent swap preserves all ordinal relationships, even
    # when the first reference to a tone precedes the note itself.
    swapped = compare(sample(90, 200, 76, 321, 0.7), ref)
    if not (swapped['StringLaneRamp.target'] == 1 and swapped['NoteOn.tone_id'] == 2
            and swapped['NoteGlide.predecessor_tone_id'] == 1 and swapped['NoteOff.tone_id'] == 1):
        raise AssertionError('same-shape tone swap')
    regrouped = compare(sample(200, 90, 76, 8, 0.7), ref)
    if regrouped['NoteOn.voicing_id'] != 2 or regrouped['NoteGlide.voicing_id'] != 1:
        raise AssertionError('same-shape voicing renumbering')

    def changed(reason, key, value):
        report = deepcopy(bmz)
        target = report if isinstance(key[0], str) else report['nodes']['private.instrument']
        for part in key[:-1]:
            target = target[part]
        target[key[-1]] = value
        d = compare(report, ref)
        if reason not in d or d.first is None or 'private' in json.dumps([d.first, d]):
            raise AssertionError(reason)

    changed('header.sample_rate', ('sample_rate',), 48_000)
    changed('bmz.outside_range', ('end_frame',), 152)
    changed('bmz.invalid_report', ('unbounded',), 0)
    changed('bmz.has_events', ('has_events',), False)
    changed('unsupported.different', ('unsupported',), ['private'])
    changed('node.missing', ('nodes',), {})
    changed('event.frame', (10, 0), 133)  # identical offset one block later
    changed('event.offset', (11, 1), 0)
    changed('NoteOn.velocity', (5, 2, 'NoteOn', 'velocity'), 0.70000005)
    changed('NoteOn.pitch_midi', (6, 2, 'NoteOn', 'pitch_midi'), 64.0000000001)
    changed('NoteOn.voicing_id', (6, 2, 'NoteOn', 'voicing_id'), 333)
    changed('NoteGlide.predecessor_tone_id', (9, 2, 'NoteGlide', 'predecessor_tone_id'), 200)
    changed('NoteGlide.glide_frames', (9, 2, 'NoteGlide', 'glide_frames'), 11)
    changed('NoteOff.tone_id', (11, 2, 'NoteOff', 'tone_id'), 90)
    changed('VoiceExpression.voice_slot', (7, 2, 'VoiceExpression', 'voice_slot'), 0)
    changed('VoiceExpressionRamp.duration_frames', (8, 2, 'VoiceExpressionRamp', 'duration_frames'), 8)
    changed('ParamLinearRamp.target', (3, 2, 'ParamLinearRamp', 'target'), 0.5)
    changed('StringLaneRamp.target', (4, 2, 'StringLaneRamp', 'target'), {'Tone': 90})
    changed('bmz.invalid_event', (4, 2), {'private': {}})
    changed('bmz.invalid_event', (5, 2, 'NoteOn', 'voice_slot'), False)
    changed('bmz.invalid_event', (5, 2, 'NoteOn', 'velocity'), float('nan'))
    rows = bmz['nodes']['private.instrument']
    changed('event.kind', ('nodes', 'private.instrument'), [rows[1], rows[0], *rows[2:]])
    changed('event.missing', ('nodes', 'private.instrument'), rows[:-1])
    if not compare(bmz, ref, requested=DEFAULT)['bmz.wrong_request'] or not compare(
            bmz | {'unsupported': ['x']}, ref | {'unsupported': ['x']}):
        raise AssertionError('wrong invocation or unsupported projection accepted')

    # The final ramp finishes after the last note. Its endpoint, not just
    # the last row, must be inside the effective half-open range.
    oracle = dict(zip(HEADER, DEFAULT), nodes={'private.instrument': [
        [111, 111, rows[3][2]], [126, 126, rows[10][2]]]}, unsupported=[])
    whole = oracle | dict(unbounded=True, has_events=True, end_frame=143)
    if compare(whole, oracle, requested=DEFAULT):
        raise AssertionError('unbounded request versus oracle sentinel')
    if not compare(whole | {'end_frame': 142}, oracle)['bmz.effective_end']:
        raise AssertionError('excluded ramp endpoint')
    if not compare(whole | {'unbounded': False}, oracle)['header.end_frame']:
        raise AssertionError('wrong request hidden by matching rows')
    empty = oracle | {'nodes': {}}
    if compare(empty | dict(unbounded=True, has_events=False), empty, requested=DEFAULT):
        raise AssertionError('empty unbounded schedule')


class PrivateParser(argparse.ArgumentParser):
    def error(self, message):
        self.exit(2, 'Invalid arguments or missing inputs; see --help.\n')


def frame_range(text):
    parts = text.split(':')
    if len(parts) != 2 or not all(s.isascii() and s.isdecimal() for s in parts):
        raise ValueError
    start, end = map(int, parts)
    if not start < end < 1 << 64:
        raise ValueError
    return start, end


def main():
    parser = PrivateParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('bmz', type=Path, nargs='?')
    parser.add_argument('root', type=Path, nargs='?', help='score tree or one .mz file')
    parser.add_argument('--reference', type=Path, help='detached Rust scheduler oracle')
    parser.add_argument('--jobs', type=int, default=4)
    parser.add_argument('--only-from', type=Path, metavar='REPORT',
                        help='rerun targets_by_hash failures from a report with the same root')
    parser.add_argument('--sample-rate', type=int, default=DEFAULT[0])
    parser.add_argument('--block-size', type=int, default=DEFAULT[1])
    parser.add_argument('--frames', type=frame_range, default=DEFAULT[2:], metavar='START:END',
                        help='half-open frame range; chase at START if nonzero')
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument('--single', action='store_true', help='evaluate a directory itself, not its descendants')
    mode.add_argument('--probes', action='store_true', help='run the fixed public score, rate, block and seek matrix')
    mode.add_argument('--self-check', action='store_true', help='check synthetic reports only; no executables needed')
    opts = parser.parse_args()
    if opts.only_from and opts.self_check:
        parser.error('self-check takes no failure selection')
    if opts.self_check:
        self_check()
        print('Schedule comparison self-checks passed.')
        return 0
    if (not shutil.which('bwrap') or opts.jobs < 1 or not 0 < opts.sample_rate < 1 << 32
            or not 0 < opts.block_size < 1 << 32
            or any(not p or not p.is_file() or not os.access(p, os.X_OK) for p in (opts.bmz, opts.reference))):
        parser.error('invalid inputs')
    settings = (opts.sample_rate, opts.block_size, *opts.frames)
    if opts.probes:
        if opts.root or settings != DEFAULT:
            parser.error('fixed probes take no corpus or schedule overrides')
        with tempfile.TemporaryDirectory(prefix='bmz-schedule-') as tmp:
            root = Path(tmp)
            tasks, skipped = list(probes(root)), Counter()
            if opts.only_from:
                paths = dict.fromkeys(task[0] for task in tasks)
                selected = set(PROJECTS['only_failures'](paths, opts.only_from, skipped))
                tasks = [task for task in tasks if task[0] in selected]
            return run(opts, root, tasks, skipped)
    if not opts.root or opts.root.is_symlink():
        parser.error('invalid root')
    root = opts.root.resolve()
    if root.is_file() and root.name.endswith('.mz'):
        root, targets, skipped = root.parent, [Path(root.name)], Counter()
    elif root.is_dir():
        targets, skipped = ([Path('.')], Counter()) if opts.single else PROJECTS['discover'](root, include_hidden=True)
    else:
        parser.error('invalid root')
    if not targets:
        parser.error('no sources')
    if opts.only_from:
        targets = PROJECTS['only_failures'](targets, opts.only_from, skipped)
    return run(opts, root, [(path, settings, None) for path in targets], skipped)


if __name__ == '__main__':
    try:
        raise SystemExit(main())
    except (OSError, RuntimeError):
        raise SystemExit('Cannot inspect the corpus or run the sandbox.') from None
