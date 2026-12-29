"""Compare detached eval --json event streams without publishing score data.

python3 tools/check-events.py build/bmz examples --reference /path/to/mz
python3 tools/check-events.py build/bmz examples --reference /path/to/mz --midi
python3 tools/check-events.py --self-check

--midi compares complete SMFs by track ordinal, absolute tick and in-track
message order, including metadata and end markers. Same bytes are counted
separately: running status can give an identical stream a different encoding.

compare(bmz, reference) accepts decoded reports and returns a Counter of fixed
reason codes. Counts are differing rows/fields, not edit distances: a missing
attack can affect the rest of an ordered stream. No report values are returned.
"""

import argparse
from collections import Counter, defaultdict
from concurrent.futures import ProcessPoolExecutor
from functools import cache
from itertools import groupby, pairwise, repeat, zip_longest
import json
from math import ceil, floor, isfinite, log
from operator import itemgetter
import os
from pathlib import Path
import runpy
import shutil
from struct import Struct, error as StructError
import subprocess
import tempfile


PROJECTS = runpy.run_path(str(Path(__file__).with_name('check-projects.py')))
RATE = 48_000  # session.RATE; both schedulers round halves away from zero


def frame(seconds):
    scaled = max(0.0, seconds) * RATE
    whole = floor(scaled)
    return whole + (scaled - whole >= 0.5)


def bits(value):
    # serde serializes f32 with the shortest round-tripping decimal. Only
    # fields declared f32 in the score or event schema get this conversion.
    if type(value) not in (float, int) or not isfinite(value):
        raise ValueError('invalid scalar')
    return FLOAT.pack(value)


def curve_bits(curves, *, tagged=False):
    if not curves:
        # The dense written table emits null on notes absent from Rust's
        # sparse metadata. Performed tables preserve the Option distinction.
        return curves if tagged else None
    result = {}
    for lane, curve in curves.items():
        if isinstance(curve, dict):
            tag, = curve
            curve = curve[tag]
        elif tagged:
            raise ValueError('expected tagged expression')
        else:
            tag = 'Piecewise' if isinstance(curve, list) else 'Scalar'
        if tag == 'Piecewise':
            result[lane] = [(bits(t), bits(v)) for t, v in curve]
        elif tag == 'Scalar':
            result[lane] = bits(curve)
        else:
            raise ValueError('invalid expression')
    return result


class Differences(Counter):
    def check(self, reason, a, b):
        if a != b:
            self[reason] += 1

    def time(self, reason, a, b):
        if frame(a) != frame(b):
            self[reason + '.frame'] += 1
        if a != b:
            self[reason] += 1

    def rows(self, reason, a, b):
        if len(a) != len(b):
            self[reason + '.count'] += abs(len(a) - len(b))
        return zip(a, b)

    def keys_in_common(self, reason, a, b):
        missing = a.keys() ^ b.keys()
        if missing:
            self[reason] += len(missing)
        return a.keys() & b.keys()


class Identities(dict):
    """Resolve local IDs by ordinal; retain diagnostics after a dropped event."""

    def __init__(self, differences, prefix, rows, key, *, shared=False):
        super().__init__()
        self.differences = differences
        self.prefix = prefix
        for i, row in enumerate(rows):
            if row[key] in self:
                if not shared:
                    differences[prefix + '.duplicate'] += 1
                continue
            self[row[key]] = i

    def __missing__(self, key):
        self.differences[self.prefix + '.unresolved'] += 1
        return None


def tie(d, prefix, x, y, a_ids, b_ids):
    if x is None or y is None:
        d.check(prefix + '.tie', x is None, y is None)
        return
    d.check(prefix + '.tie_id', x['prev_tone'], y['prev_tone'])
    d.check(prefix + '.tie', a_ids[x['prev_tone']], b_ids[y['prev_tone']])
    d.time(prefix + '.glide', x['glide'], y['glide'])


def expression(t):
    # ExpressCurve::Scalar and ::Piecewise vs native scalar and [phase,value] pairs.
    return {name: (curve['Scalar'] if 'Scalar' in curve else curve['Piecewise'])
            if isinstance(curve, dict) else curve
            for name, curve in (t.get('express') or {}).items()}


def metadata(d, prefix, x, y):
    d.check(prefix + '.articulation', x.get('articulation'), y.get('articulation'))
    d.check(prefix + '.tags', x.get('tags', []), y.get('tags', []))
    a, b = x.get('bend_semitones'), y.get('bend_semitones')
    d.check(prefix + '.bend_semitones', None if a is None else bits(a), None if b is None else bits(b))
    a, b = x.get('cc', ()), y.get('cc', ())
    if a or b:
        d.check(prefix + '.cc', [(cc, bits(v)) for cc, v in a], [(cc, bits(v)) for cc, v in b])
    if prefix == 'written':
        # Blood's source table is dense and can include a lyric supplied
        # via a syllable. The effective lyric is also checked on each tone.
        d.check('written.expression', curve_bits(x.get('express', {})), curve_bits(y.get('express', {})))
        def vocal(t):
            return {k: v for k, v in (t.get('vocal') or {}).items() if k != 'lyric' and v is not None}
        d.check('written.vocal', vocal(x), vocal(y))
    else:
        # Performed metadata has the same serde schema on both sides. A
        # null table is not the same as an explicitly empty table.
        d.check(prefix + '.expression', curve_bits(x['express'], tagged=True),
                curve_bits(y['express'], tagged=True))
        d.check(prefix + '.vocal', x['vocal'], y['vocal'])


def lanes_and_gestures(meta):
    gestures, lanes = [], list(meta.get('lanes', []))
    for g in meta['gestures']:
        if 'Lane' in g:
            lanes.append(g['Lane'])
        elif 'ControlChange' in g:
            c = g['ControlChange']
            gestures.append((c['at'], 'control_change', c['cc'], bits(c['value'])))
        elif 'Keyswitch' in g:
            c = g['Keyswitch']
            gestures.append((c['at'], 'keyswitch', c['key']))
        elif 'PitchBend' in g:
            c = g['PitchBend']
            gestures.append((c['at'], 'pitch_bend', bits(c['semitones'])))
        else:
            gestures.append((g['at'], *control_payload(g)))
    units = {'None': '', 'Beats': 'beats', 'Hz': 'Hz', 'Db': 'dB', 'Ratio': 'ratio',
             'Bpm': 'bpm', 'Seconds': 's', 'Semitones': 'st', 'Pitch': 'pitch'}
    curves = []
    for lane in lanes:
        points = [(p['at'], p['value']) if isinstance(p, dict) else tuple(p) for p in lane['points']]
        curves.append((lane['name'], lane['shape'].lower().replace('_', ''),
                       units.get(lane['unit'], lane['unit']).lower(), points))
    return gestures, curves


def written(d, a, b, ma, mb):
    events = [[e['Voicing'] for e in part['events']] for part in (a, b)]
    # A split kit can have multiple one-hit events from the same voicing.
    voices = [Identities(d, 'written.voicing', rows, 'voicing_id', shared=True) for rows in events]
    ids = [Identities(d, 'written.tone', (t for e in rows for t in e['tones']), 'id') for rows in events]
    d.check('written.part', a['part_id'], b['part_id'])
    for u, v in d.rows('written.voicing', *events):
        d.check('written.voicing_id', u['voicing_id'], v['voicing_id'])
        d.check('written.gate', bits(u['gate']), bits(v['gate']))
        for key in ('at', 'dur'):
            d.check('written.' + key, u[key], v[key])
        for x, y in d.rows('written.tone', u['tones'], v['tones']):
            d.check('written.tone_id', x['id'], y['id'])
            d.check('written.tone.dur', x.get('dur', u['dur']), y.get('dur', v['dur']))
            d.check('written.tone.gate', bits(x.get('gate', u['gate'])), bits(y.get('gate', v['gate'])))
            d.check('written.pitch', x['pitch'], y['pitch'])
            d.check('written.velocity', bits(x['velocity']), bits(y['velocity']))
            tie(d, 'written', x['tie_from'], y['tie_from'], *ids)
            mx = ma['tone_meta'].get(str(x['id']), {})
            my = mb['tone_meta'].get(str(y['id']), {})
            metadata(d, 'written', mx, my)
            d.check('written.keyswitch', mx.get('keyswitch'), my.get('keyswitch'))
    for x, y in d.rows('written.syllable', a['syllables'], b['syllables']):
        d.check('written.syllable.text', x['text'], y['text'])
        for key in ('start', 'end'):
            d.check('written.syllable.span', x.get('span', x)[key], y.get('span', y)[key])
    (ga, la), (gb, lb) = map(lanes_and_gestures, (ma, mb))
    for x, y in d.rows('written.gesture', ga, gb):
        d.check('written.gesture.tick', x[0], y[0])
        d.check('written.gesture.payload', x[1:], y[1:])
    for x, y in d.rows('written.lane', la, lb):
        d.check('written.lane.identity', x[:3], y[:3])
        for p, q in d.rows('written.lane.point', x[3], y[3]):
            d.check('written.lane.tick', p[0], q[0])
            d.check('written.lane.value', p[1], q[1])
    return ids, voices


def automation(report):
    # Node numbers are process-local and path uses may be aliases (e.g. a
    # patch name instead of 'instrument'). Resolve the actual target node.
    devices = {dev['node_id']: dev['path'] for dev in report['topology']['devices']}
    lanes = defaultdict(list)
    for row in report['timeline']['automations']:
        path = devices[row['target_node']]
        lanes[path, row['param']].append(row)
    return lanes


def automations(d, a, b):
    left, right = map(automation, (a, b))
    for dest in d.keys_in_common('automation.route', left, right):
        for x, y in d.rows('automation', left[dest], right[dest]):
            if dest[1] == 65535:
                # Unresolved hosted parameters all use the same sentinel.
                # Check the actual key as well as order and numeric payload.
                d.check('automation.parameter', x['node_path'].rsplit('.', 1)[-1],
                        y['node_path'].rsplit('.', 1)[-1])
            for field in ('from_value', 'to_value'):
                d.check('automation.' + field, bits(x[field]), bits(y[field]))
            for field in ('start_tick', 'end_tick', 'smooth'):
                d.check('automation.' + field, x[field], y[field])
            for field in ('start_s', 'end_s'):
                d.time('automation.' + field, x[field], y[field])
            for p, q in d.rows('automation.point', x['waypoints'], y['waypoints']):
                d.time('automation.point.time', p['time_s'], q['time_s'])
                d.check('automation.point.value', bits(p['value']), bits(q['value']))
                for field in ('tick', 'smooth'):
                    d.check('automation.point.' + field, p[field], q[field])


def ramp_seconds(beats, start, end):
    # FormSpine::integrate_linear_bpm_ramp, not the inverse playback
    # clock's log1p formula. The std build integrates rounded endpoints.
    start, end = max(1e-6, start), max(1e-6, end)
    delta = end - start
    if abs(delta) < 1e-9:
        return beats * 60 / start
    return beats * 60 * log(end / start) / delta


def lane_seconds(timeline, tick):
    # mz eval's automation_json uses FormSpine::ticks_to_seconds. The
    # section start supplied by mz already includes all previous sections.
    ppq = timeline['ppq']
    for s in timeline['sections']:
        if tick > s['end_tick']:
            continue
        start, tempo, time = s['start_tick'], s['tempo'], s['start_s']
        if tick <= start:
            return time
        beats = (tick - start) / ppq
        if 'ConstantBpm' in tempo:
            return time + beats * 60 / tempo['ConstantBpm']
        if 'LinearRamp' in tempo:
            ramp = tempo['LinearRamp']
            first = ramp['start_bpm']
            fraction = beats / ((s['end_tick'] - start) / ppq)
            return time + ramp_seconds(beats, first, first + (ramp['end_bpm'] - first) * fraction)
        points = tempo['PiecewisePoints']
        if not points:
            return time + beats * 60 / 120
        if start < points[0][0]:
            time += (min(tick, points[0][0]) - start) / ppq * 60 / max(1e-6, points[0][1])
        for (at, bpm, ramp), (end, target, _) in pairwise(points):
            a, b = max(start, at), min(tick, end)
            if b <= a:
                continue
            beats = (b - a) / ppq
            if ramp:
                first = bpm + (target - bpm) * ((a - at) / (end - at))
                last = bpm + (target - bpm) * ((b - at) / (end - at))
                time += ramp_seconds(beats, first, last)
            else:
                time += beats * 60 / max(1e-6, bpm)
        last = max(start, points[-1][0])
        if tick > last:
            time += (tick - last) / ppq * 60 / max(1e-6, points[-1][1])
        return time
    tail = timeline['export_tail']
    if tail is None:
        return 0.0
    return tail['start_s'] + (tick - tail['start_tick']) / ppq * 60 / max(1e-6, tail['bpm'])


def lane_events(report, part):
    # mz lowers ScoreGesture::Lane directly into timeline automation. bmz
    # also exposes the unscaled score-time projection in performed.gestures.
    events = []
    for name, shape, _, points in lanes_and_gestures(report['part_performance'][part])[1]:
        prev = None
        for tick, value in points:
            end = lane_seconds(report['timeline'], tick)
            at = end if prev is None or shape == 'step' else prev
            events.append((at, end - at, (name, shape, value)))
            prev = end
    return sorted(events, key=lambda event: event[0])


FLOAT = Struct('!f')
LANES = {'volume': 'volume', 'pan': 'pan', 'expression': 'expression', 'expr': 'expression',
         'pitch': 'tuning', 'tuning': 'tuning', 'level': 'level', 'vibrato': 'vibrato',
         'brightness': 'brightness', 'timbre': 'brightness', 'pressure': 'pressure', 'aftertouch': 'pressure'}
ZONE_RAMPS = frozenset(('volume', 'expression', 'level'))
ALL_RAMPS = frozenset(LANES.values())


def f32(value):
    # serde emits the shortest decimal round-tripping to *single* precision.
    # Parsing that decimal as a Python double can move a knot across a frame.
    return FLOAT.unpack(FLOAT.pack(value))[0]


def ramp_lanes(instrument):
    if instrument == 'sampler.zones':
        return ZONE_RAMPS
    if instrument in ('synth.woodwind', 'synth.string_instrument', 'plugin', 'clap', 'vst3'):
        return ALL_RAMPS
    return ()


def interpolate(a, b, fraction):
    return f32(a + f32(f32(b - a) * f32(fraction)))


def samples(points, span):
    steps = min(64, max(2, ceil(span / 0.015)))
    k = 0
    for i in range(steps + 1):
        phase = f32(i / steps)
        while k < len(points) and points[k][0] < phase:
            k += 1
        if not points:
            value = 0
        elif k == 0 or k == len(points):
            value = points[0 if k == 0 else -1][1]
        else:
            start, a = points[k - 1]
            end, b = points[k]
            width = max(f32(end - start), f32(1e-6))
            value = interpolate(a, b, min(1, max(0, f32(phase - start) / width)))
        yield phase, value


def native_expression(p, instrument=''):
    # Mirror mz's emit_performed, not a renderer-specific audio simulation.
    # Limits and ramp lengths are differences of *absolute* frame boundaries.
    ramps = ramp_lanes(instrument)
    strings = p['string_plan'] is not None
    limits = [None] * len(p['tones'])
    next_onset = {}
    for i in reversed(range(len(limits))):
        slot = p['allocations'][i][0]
        limits[i] = next_onset.get(slot, float('inf'))
        next_onset[slot] = frame(p['tones'][i]['onset_s'])
    events = []
    for i, (tone, limit) in enumerate(zip(p['tones'], limits)):
        start = tone['onset_s']
        onset = frame(start)
        if onset >= limit:
            continue
        span = max(0, tone['release_s'] - start)
        slot = p['allocations'][i][0]
        curves = expression(tone)
        bend = f32(tone['bend_semitones']) if strings and tone['bend_semitones'] is not None else 0
        if bend and not curves.keys() & {'pitch', 'tuning'}:
            events.append((onset, 0, (i, slot, 'tuning', bend, 'step')))
        for key in sorted(curves):
            name = LANES.get(key)
            if not name:
                continue
            curve = curves[key]
            bias = bend if name == 'tuning' else 0
            if not isinstance(curve, list):
                events.append((onset, 0, (i, slot, name, f32(f32(curve) + bias), 'step')))
                continue
            points = [(f32(t), f32(v)) for t, v in curve]
            if not strings and name not in ramps:
                for phase, value in samples(points, span):
                    at = frame(start + phase * span)
                    if at >= limit:
                        break
                    events.append((at, 0, (i, slot, name, value, 'step')))
                continue
            value = points[0][1] if points else 0
            events.append((onset, 0, (i, slot, name, f32(value + bias), 'step')))
            if not span:
                continue
            prev = onset
            for phase, target in sorted(points, key=lambda point: point[0]):
                if prev >= limit:
                    break
                end = frame(start + min(1, max(0, phase)) * span)
                if end > limit:
                    target = interpolate(value, target, f32(limit - prev) / f32(end - prev))
                    end = limit
                if end > prev or target != value:
                    shape = 'step' if end == prev else 'linear'
                    events.append((prev, end - prev, (i, slot, name, f32(target + bias), shape)))
                prev, value = end, target
    return sorted(events, key=lambda event: event[0])


def check_ramp(d, prefix, c):
    # eval retains the unquantized ramp as well as the data needed to
    # sample it. Verify the seconds-domain payload before projecting it.
    start, end, limit = c['at'], c['endpoint'], c['takeover']
    target = f32(c['target'])
    if 0 <= limit < end:
        target = interpolate(f32(c['previous']), target, (limit - start) / (end - start))
        end = limit
    d.time(prefix + '.expression.duration', c['duration'], end - start)
    d.check(prefix + '.expression.payload', bits(c['value']), bits(target + f32(c['bias'])))


def expression_events(p, ids, instrument):
    if 'controls' not in p:
        return native_expression(p, instrument)
    # Raw controls are sorted by seconds. Once rounded, sound.order_events
    # resolves ties by program sequence, not by sub-frame onset or tone ID.
    controls = (c for c in p['controls'] if c['kind'] == 'expression')
    events = []
    for at, group in groupby(controls, lambda c: frame(c['at'])):
        for c in sorted(group, key=itemgetter('sequence')):
            # perform.sampled clips a ramp *between absolute frames*.
            limit = frame(c['takeover']) if c['takeover'] >= 0 else None
            if limit is not None and at >= limit:
                continue
            duration, value = 0, c['value']
            if c['duration']:
                end = frame(c['endpoint'])
                if at == end and c['previous'] == c['target']:
                    continue
                target = f32(c['target'])
                if limit is not None and end > limit:
                    target = interpolate(f32(c['previous']), target, f32(limit - at) / f32(end - at))
                    end = limit
                duration = min(0xffffffff, end - at)
                value = f32(target + f32(c['bias']))
            payload = ids[c['tone']], c['voice'], c['lane'], value, 'linear' if duration else 'step'
            events.append((at, duration, payload))
    return events


def compare_expression(d, prefix, a, b):
    for x, y in d.rows(prefix, a, b):
        d.check(prefix + '.time.frame', x[0], y[0])
        d.check(prefix + '.duration.frame', x[1], y[1])
        left, right = x[2], y[2]
        if left[:3] != right[:3] or left[4] != right[4] or bits(left[3]) != bits(right[3]):
            d[prefix + '.payload'] += 1


STRING_PARAMS = {'vibrato_depth': 10, 'vibrato_rate': 11, 'mute_grams': 12}


def string_event(c, ids):
    if c.get('kind') == 'string':
        if c['lane'] == 'bow_turn':
            return 'bow', ids[c['tone']], c['value']
        return 'ramp', ('Tone', ids[c['tone']]), STRING_PARAMS.get(c['lane'], c['lane']), bits(c['value'])
    target = c['target']
    if isinstance(target, dict):
        for kind in ('Tone', 'ToneExpression'):
            if kind in target:
                target = (kind, ids[target[kind]])
    return 'ramp', target, c['param'], bits(c['value'])


def control_payload(c):
    if c['kind'] == 'cc':
        return 'control_change', c['number'], bits(c['value'])
    if c['kind'] == 'ks':
        return 'keyswitch', c['number']
    if c['kind'] == 'bend':
        return 'pitch_bend', bits(c['value'])
    if c['kind'] == 'lane':
        return c['lane'], c['shape'].replace('_', ''), c['value']
    raise ValueError('unrecognized control')


def gesture_events(d, prefix, report, p, ids):
    streams = defaultdict(list)
    native = 'controls' in p
    techniques, channel, strings = [], [], []
    for g in p['gestures']:
        at, kind = g['time_s'], g['kind']
        if kind == 'control_change':
            payload = kind, g['cc'], bits(g['value'])
        elif kind == 'keyswitch':
            payload = kind, g['key']
        elif kind == 'pitch_bend':
            payload = kind, bits(g['semitones'])
        elif kind == 'other':
            body = g['gesture']
            variant, = body
            fields = body[variant]
            if variant == 'StringTechniqueSet':
                index = ids[fields['tone_id']]
                tech = fields['technique']
                techniques.append((at, index, tech))
                payload = variant, index, tech
            elif variant == 'StringBowTurn':
                payload = 'bow', ids[fields['tone_id']], {'Up': 1, 'Down': -1}[fields['direction']]
                strings.append((at, 0, payload))
            elif variant == 'StringLaneRamp':
                payload = string_event(fields, ids)
                strings.append((at, fields['duration_frames'] / RATE, payload))
                payload = (*payload, fields['duration_frames'])
            else:
                fields = dict(fields)
                for key in ('tone_id', 'predecessor_tone_id'):
                    if key in fields:
                        fields[key] = ids[fields[key]]
                for key in ('value', 'target', 'velocity', 'release_velocity', 'semitones'):
                    if key in fields:
                        fields[key] = bits(fields[key])
                payload = variant, fields
        else:
            raise ValueError('unrecognized gesture')
        streams['gesture'].append((at, 0, payload))
        if kind != 'other':
            channel.append((at, 0, payload))
    for r in p['string_ramps']:
        streams['string'].append((r['at'], r['duration'], string_event(r, ids)))
    # Never sort the serialized streams: compare their original order even
    # when the time is equal and the gesture variants are different.
    notes = (p['string_plan'] or {}).get('notes', [])
    expected = [(t['onset_s'], ids[n['tone_id']], n['technique']) for t, n in zip(p['tones'], notes)]
    for x, y in d.rows(prefix + '.technique', techniques, expected):
        d.time(prefix + '.technique.time', x[0], y[0])
        d.check(prefix + '.technique.payload', x[1:], y[1:])
    if not native:
        streams['lane'] = lane_events(report, p['part'])
        streams['chase'] = channel
    else:
        controls = defaultdict(list)
        for c in p['controls']:
            kind = c['kind']
            if kind == 'expression':
                d.check(prefix + '.expression.shape', c['shape'], 'linear' if c['duration'] else 'step')
                if c['duration']:
                    check_ramp(d, prefix, c)
                continue
            elif kind == 'string':
                payload = string_event(c, ids)
            else:
                payload = control_payload(c)
                if kind != 'lane':
                    kind = 'gesture'
            if c['tone'] and (kind == 'string' or c['tone'] in ids):
                index = ids[c['tone']]
                if index is not None and index < len(p['allocations']):
                    d.check(prefix + '.control.voice', c['voice'], p['allocations'][index][0])
            controls[kind].append((c['at'], c['duration'], payload))
        # The scheduler prioritizes keyswitches and native parameter changes
        # at equal times; the eval gesture array retains score insertion order.
        channel.sort(key=lambda e: (e[0], e[2][0] != 'keyswitch'))
        strings.extend(streams['string'])
        strings.sort(key=lambda e: (e[0], e[2][0] == 'bow'))
        timed(d, prefix + '.control.gesture', controls['gesture'], channel)
        timed(d, prefix + '.control.string', controls['string'], strings)
        streams['lane'] = controls['lane']
        streams['chase'] = controls['gesture']
    return streams


def timed(d, prefix, a, b):
    for x, y in d.rows(prefix, a, b):
        d.time(prefix + '.time', x[0], y[0])
        d.time(prefix + '.duration', x[1], y[1])
        d.check(prefix + '.payload', x[2], y[2])


def chase(d, prefix, streams, sections):
    # Compare the controller state recoverable just *before* each section
    # seek. Events at the seek frame belong to playback, not to the chase.
    positions = [0, 0]
    states = [{}, {}]
    for section in sections[1:]:
        boundary = frame(section['start_s'])
        for i, stream in enumerate(streams):
            events = stream.get('chase', stream['gesture'])
            while positions[i] < len(events) and frame(events[positions[i]][0]) < boundary:
                payload = events[positions[i]][2]
                positions[i] += 1
                if payload[0] in ('keyswitch', 'control_change', 'pitch_bend'):
                    states[i][payload[:-1]] = payload[-1]
        d.check(prefix + '.chase', *states)


def string_notes(plan, ids):
    for n in (plan or {}).get('notes', []):
        yield (ids[n['tone_id']], n['string_idx'], n['hand_position'], n['bow_dir'],
               n['bow_span_id'], n['technique'])


def performance(d, prefix, a, b, reports, written_ids, voices, instrument=''):
    for field in ('name', 'part', 'max_voices', 'release_tail_s'):
        d.check(prefix + '.' + field, a[field], b[field])
    ids = [Identities(d, prefix + '.tone', p['tones'], 'tone_id') for p in (a, b)]
    for p in (a, b):
        d.check(prefix + '.allocation.count', len(p['tones']), len(p['allocations']))
        held = {t['tie_from']['prev_tone'] for t, (_, glide) in zip(p['tones'], p['allocations'])
                if glide and t['tie_from']}
        for t, (slot, glide) in zip(p['tones'], p['allocations']):
            if 'voice' in t:
                d.check(prefix + '.voice', t['voice'], slot)
                d.check(prefix + '.legato', t['legato'], glide)
                d.check(prefix + '.sustained', t['sustained'], t['tone_id'] in held)
                if t['tie_from']:
                    d.time(prefix + '.glide', t['glide_s'], t['tie_from']['glide'])
    for x, y in d.rows(prefix + '.tone', a['tones'], b['tones']):
        # IDs are reproducible; check them independently of ordinal links.
        # A renumbered stream can have correct predecessor/parent relations.
        for field in ('tone_id', 'score_tone_id', 'voicing_id'):
            d.check(prefix + '.' + field, x[field], y[field])
        d.check(prefix + '.origin', written_ids[0][x['score_tone_id']], written_ids[1][y['score_tone_id']])
        d.check(prefix + '.voicing', voices[0][x['voicing_id']], voices[1][y['voicing_id']])
        d.check(prefix + '.velocity', bits(x['velocity']), bits(y['velocity']))
        for field in ('start_tick', 'end_tick', 'pitch_midi', 'lyric', 'phones'):
            d.check(prefix + '.' + field, x[field], y[field])
        for field in ('onset_s', 'release_s', 'dur_s'):
            d.time(prefix + '.' + field, x[field], y[field])
        tie(d, prefix, x['tie_from'], y['tie_from'], *ids)
        metadata(d, prefix, x, y)
        d.check(prefix + '.slur', x['slur'], y['slur'])
    for x, y in d.rows(prefix + '.allocation', a['allocations'], b['allocations']):
        d.check(prefix + '.slot', x[0], y[0])
        d.check(prefix + '.legato', x[1], y[1])
    for x, y in d.rows(prefix + '.stolen', a['stolen'], b['stolen']):
        for field in ('tone_id', 'by'):
            d.check(prefix + '.stolen.' + field + '.id', x[field], y[field])
            d.check(prefix + '.stolen.' + field, ids[0][x[field]], ids[1][y[field]])
        d.time(prefix + '.stolen.time', x['at'], y['at'])
        d.check(prefix + '.stolen.slot', x['slot'], y['slot'])
        d.check(prefix + '.stolen.held', x['held'], y['held'])
    d.check(prefix + '.string.plan', a['string_plan'] is None, b['string_plan'] is None)
    notes = [list(string_notes(p['string_plan'], index)) for p, index in zip((a, b), ids)]
    for x, y in d.rows(prefix + '.string.note', *notes):
        d.check(prefix + '.string.fingering', x[:3], y[:3])
        d.check(prefix + '.string.bow', x[3:5], y[3:5])
        d.check(prefix + '.string.technique', x[5:], y[5:])
    streams = [gesture_events(d, prefix, report, p, index)
               for report, p, index in zip(reports, (a, b), ids)]
    for stream in ('gesture', 'string', 'lane'):
        timed(d, prefix + '.' + stream, streams[0][stream], streams[1][stream])
    chase(d, prefix, streams, reports[1]['timeline']['sections'])
    if any(t.get('express') or (p['string_plan'] and t.get('bend_semitones'))
           for p in (a, b) for t in p['tones']) or any(
               c['kind'] == 'expression' for p in (a, b) for c in p.get('controls', ())):
        left = expression_events(a, ids[0], instrument)
        right = expression_events(b, ids[1], instrument)
        compare_expression(d, prefix + '.expression', left, right)


def routes(d, report):
    generic, targets = report['performed'], report['target_performances']
    plans = {p['name']: p for p in generic.values()}
    if len(plans) != len(generic) or plans.keys() & targets.keys():
        raise ValueError('duplicate performance')
    plans.update(targets)
    tracks = {t['track_id']: t for t in report['topology']['tracks']}
    devices = {dev['node_id']: dev for dev in report['topology']['devices']}
    # Blood inventories author tracks and their pads, whereas Rust flattens
    # an expanded kit into per-pad tracks. Resolve only actual pad bindings.
    instruments = {dev['path']: node for node, dev in devices.items()}
    for t in report['topology']['tracks']:
        for pad in t.get('pads', []):
            key = pad['id']
            if key in report['track_performances'] and key not in tracks:
                tracks[key] = {'part_id': key, 'instrument_node': instruments[key + '.instrument']}
    used = defaultdict(set)
    result = {}
    for track, name in report['track_performances'].items():
        # eval plans implicit studio tracks outside the authored topology.
        # Validate the reported row itself; never manufacture a missing one.
        if (not tracks and track in generic and track in report['parts']
                and name == track + '/generic' and generic[track]['name'] == name
                and generic[track]['part'] == track and report['parts'][track]['part_id'] == track):
            used[track].add(name)
            result[track] = (generic[track], False, 'synth.studio', None)
            continue
        if name not in plans or track not in tracks:
            d['track.unresolved'] += 1
            continue
        plan, node = plans[name], tracks[track]
        d.check('track.binding', node['part_id'], plan['part'])
        d.check('track.name', name, plan['name'])
        instrument = devices[node['instrument_node']]['spec']['type_id'] if node['instrument_node'] is not None else None
        if instrument and instrument.startswith(('plugin.', 'clap.', 'vst3.')):
            instrument = 'plugin'
        if instrument and instrument.startswith('patch.'):
            instrument = 'patch'
        used[plan['part']].add(name)
        # A target's key is local, but a violin and a cello (or one vs
        # several players) are different choices even for a silent part.
        policy = name.removeprefix(plan['part'] + '/').split('/')
        if policy[0] == 'bass':
            policy[0] = 'contrabass'
        strings = tuple(policy[:3]) if policy[0] in ('violin', 'viola', 'cello', 'contrabass') else None
        result[track] = (plan, name in targets, instrument, strings)
    d.check('track.ambiguity', {k: set(v) for k, v in report['ambiguous_parts'].items()},
            {k: v for k, v in used.items() if len(v) > 1})
    if targets.keys() - set(report['track_performances'].values()):
        d['track.unrouted'] += 1
    return result


def compare(bmz, reference, *, coverage=None):
    """Return discrepancy counts; an empty Counter means parity. Inputs are not modified."""
    d = Differences()
    reports = bmz, reference
    d.check('written.ppq', bmz['timeline']['ppq'], reference['timeline']['ppq'])
    automations(d, *reports)
    parts = {}
    for part in d.keys_in_common('written.parts', bmz['parts'], reference['parts']):
        parts[part] = written(d, bmz['parts'][part], reference['parts'][part],
                              bmz['part_performance'][part], reference['part_performance'][part])
    pairs = {}
    for part in d.keys_in_common('generic.parts', bmz['performed'], reference['performed']):
        if part in parts:
            a, b = bmz['performed'][part], reference['performed'][part]
            rows = Differences()
            performance(rows, 'generic', a, b, reports, *parts[part])
            d.update(rows)
            pairs[a['name'], b['name'], ()] = {'track' + k[len('generic'):]: v for k, v in rows.items()}
    actual, expected = (routes(d, report) for report in reports)
    # Compare the projections selected by tracks, not a zip of target maps.
    # Shared layers count once per affected track without re-walking the plan.
    for track in d.keys_in_common('track.missing', actual, expected):
        x, y = actual[track], expected[track]
        d.check('track.target', x[1:], y[1:])
        a, b = x[0], y[0]
        if a['part'] != b['part']:
            d['track.part'] += 1
            continue
        if a['part'] not in parts:
            continue
        instrument = y[2]
        ramps = ramp_lanes(instrument)
        generic_only = not x[1]
        if coverage is not None:
            coverage['generic_only' if generic_only else 'track_specific'] += 1
        # mz shares generic tones across instruments but schedules their
        # expression differently. Do not mistake generic-only eval controls
        # for observed zone/host ramps: report this coverage gap separately.
        if generic_only and ramps:
            if coverage is not None:
                coverage['generic_only.ramp_instrument'] += 1
            if any(isinstance(c, list) and LANES.get(k) in ramps
                   for t in b['tones'] for k, c in expression(t).items()):
                if coverage is not None:
                    coverage['generic_only.projected_expression'] += 1
                compare_expression(d, 'track.projected_expression', native_expression(a, instrument),
                                   native_expression(b, instrument))
            ramps = ()
        pair = a['name'], b['name'], ramps
        if pair not in pairs:
            rows = Differences()
            performance(rows, 'track', a, b, reports, *parts[a['part']], instrument)
            pairs[pair] = rows
        d.update(pairs[pair])
    return d


def evaluate(command, path):
    try:
        run = subprocess.run([*command, './' + str(path)], stdin=subprocess.DEVNULL,
                             stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=60)
    except subprocess.TimeoutExpired:
        return 'timeout', None
    except OSError:
        return 'sandbox_error', None
    if run.returncode == 3:
        return 'rejected', None
    if run.returncode:
        return 'execution_error', None
    try:
        report = json.loads(run.stdout)
        required = ('parts', 'part_performance', 'performed', 'track_performances',
                    'target_performances', 'ambiguous_parts', 'topology', 'timeline')
        if not isinstance(report, dict) or not all(isinstance(report.get(k), dict) for k in required):
            return 'invalid_report', None
        return None, report
    except (ValueError, RecursionError):
        pass
    return 'invalid_json', None


def check(path, bmz, reference):
    error, expected = evaluate(reference, path)
    coverage = Counter()
    if error == 'rejected':
        return None, coverage
    if error:
        return Counter({'reference.' + error: 1}), coverage
    error, actual = evaluate(bmz, path)
    if error:
        return Counter({'bmz.' + error: 1}), coverage
    try:
        return compare(actual, expected, coverage=coverage), coverage
    except (KeyError, ValueError, TypeError, IndexError, AttributeError, ArithmeticError, RecursionError):
        # A broken report is a failure, not a compile rejection. In particular
        # KeyError and JSON exceptions must never expose names or report text.
        return Counter({'invalid_report': 1}), Counter()


@cache
def interchange():
    return runpy.run_path(str(Path(__file__).with_name('check-interchange.py')))


def midi_events(raw):
    for index, chunk in enumerate(interchange()['midi_chunks'](raw)):
        for event in chunk:
            yield (index, *event)


def compare_midi(actual, expected):
    coverage = Counter(same_bytes=int(actual == expected))
    try:
        for a, b in zip_longest(midi_events(actual), midi_events(expected)):
            if a != b:
                if a is None or b is None:
                    reason = 'length'
                elif a[0] != b[0]:
                    reason = 'track'
                elif a[1] != b[1]:
                    reason = 'tick'
                elif a[2] != b[2]:
                    reason = 'status'
                else:
                    reason = 'meta' if a[2] == 255 else 'payload'
                return Counter({'midi.' + reason: 1}), Counter()
            coverage['events'] += 1
            if a[2] != 255:
                coverage['channel_messages'] += 1
                if a[2] >> 4 == 9 and a[-1]:
                    coverage['note_on'] += 1
    except (AssertionError, ValueError, IndexError, StructError):
        return Counter(invalid_report=1), Counter()
    return Counter(), coverage


def check_midi(path, bmz, reference):
    files = []
    for side, command in (('reference', reference), ('bmz', bmz)):
        # Only this export's empty scratch directory is writable.
        with tempfile.TemporaryDirectory(dir='/tmp') as out:
            boundary = command.index('--')
            args = [*command[:boundary], '--bind', out, '/out', *command[boundary:],
                    './' + str(path), '-o', '/out/check.mid']
            try:
                run = subprocess.run(args, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                                     stderr=subprocess.DEVNULL, timeout=90)
            except subprocess.TimeoutExpired:
                return Counter({side + '.timeout': 1}), Counter()
            if run.returncode == 3 and side == 'reference':
                return None, Counter()
            if run.returncode:
                reason = 'rejected' if run.returncode == 3 else 'execution_error'
                return Counter({side + '.' + reason: 1}), Counter()
            dest = Path(out) / 'check.mid'
            if dest.is_symlink() or not dest.is_file():
                return Counter({side + '.missing_midi': 1}), Counter()
            files.append(dest.read_bytes())
    return compare_midi(files[1], files[0])


class PrivateParser(argparse.ArgumentParser):
    def error(self, message):
        self.exit(2, 'Invalid arguments; see --help. Expected executables, a score directory '
                     'or .mz file, Bubblewrap, and a positive worker count.\n')


def main():
    parser = PrivateParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('bmz', type=Path, nargs='?')
    parser.add_argument('root', type=Path, nargs='?', help='score tree or one .mz file')
    parser.add_argument('--reference', type=Path, help='original mz executable (required for comparisons)')
    parser.add_argument('--packs', type=Path, help='mount an existing sample vault read-only')
    parser.add_argument('--jobs', type=int, default=4)
    parser.add_argument('--midi', action='store_true', help='compare complete MIDI exports instead of eval projections')
    parser.add_argument('--only-from', type=Path, metavar='REPORT',
                        help='rerun targets_by_hash failures from a report with the same root')
    parser.add_argument('--self-check', action='store_true', help='run public synthetic report checks only')
    opts = parser.parse_args()
    if opts.only_from and opts.self_check:
        parser.error('self-check takes no failure selection')
    if opts.self_check:
        checks = runpy.run_path(str(Path(__file__).with_name('check-events-selfcheck.py')))
        checks['run'](compare, native_expression, PROJECTS, lane_seconds, expression_events)
        checks['midi'](compare_midi, interchange())
        print('Event comparison self-checks passed.')
        return 0
    if (not shutil.which('bwrap') or opts.jobs < 1 or not opts.root or opts.root.is_symlink()
            or any(not p or not p.is_file() or not os.access(p, os.X_OK) for p in (opts.bmz, opts.reference))
            or (opts.packs and not opts.packs.is_dir())):
        parser.error('invalid inputs')
    root = opts.root.resolve()
    if root.is_file() and root.name.endswith('.mz'):
        root, targets, skipped = root.parent, [Path(root.name)], Counter()
    elif root.is_dir():
        targets, skipped = PROJECTS['discover'](root, include_hidden=True)
    else:
        parser.error('invalid root')
    if not targets:
        parser.error('no sources')
    if opts.only_from:
        targets = PROJECTS['only_failures'](targets, opts.only_from, skipped)
    packs = opts.packs.resolve() if opts.packs else None
    action = 'dawproject' if opts.midi else 'eval'
    bmz = PROJECTS['command'](root, opts.bmz.resolve(), False, packs, action)
    reference = PROJECTS['command'](root, opts.reference.resolve(), True, packs, action)
    affected, counts, failures = Counter(), Counter(), {}
    errors, rejected = Counter(), []
    coverage = Counter()
    matched = mismatched = 0
    # Only counters cross the process boundary, even for very large reports.
    with ProcessPoolExecutor(min(opts.jobs, len(targets))) as workers:
        results = workers.map(check_midi if opts.midi else check, targets, repeat(bmz), repeat(reference))
        for path, (result, observed) in zip(targets, results):
            coverage.update(observed)
            if result is not None and not result:
                matched += 1
                continue
            digest = PROJECTS['digest'](path)
            if result is None:
                skipped['reference rejected'] += 1
                rejected.append(digest)
                continue
            failures[digest] = result
            if any(k.startswith(('reference.', 'bmz.')) or k == 'invalid_report' for k in result):
                errors.update(result)
            else:
                mismatched += 1
                affected.update(result.keys())
                counts.update(result)
    print(json.dumps({'targets': len(targets), 'compared': matched + mismatched,
                      'matched': matched, 'mismatched': mismatched, 'skipped': skipped,
                      ('midi_coverage' if opts.midi else 'track_coverage'): coverage,
                      'reference_rejected_hashes': rejected, 'errors': errors,
                      'failed': len(failures), 'differences': affected, 'counts': counts,
                      'targets_by_hash': failures}, sort_keys=True, indent=2))
    return int(bool(failures))


if __name__ == '__main__':
    try:
        raise SystemExit(main())
    except (OSError, RuntimeError):
        raise SystemExit('Cannot inspect the corpus or run the sandbox.') from None
