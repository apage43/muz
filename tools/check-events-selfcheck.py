"""Synthetic eval documents for check-events.py --self-check. No score or engine needed."""

from collections import Counter
from copy import deepcopy
import json
from pathlib import Path
from tempfile import TemporaryDirectory


def midi(compare, interchange):
    smf, track = interchange['smf'], interchange['track']
    name = (0, 'ff 03 01 61')
    conductor = track(name, (0, 'ff 51 03 07 a1 20'))
    first, second = (0, '90 40 7f'), (0, '90 43 7f')
    end = (12, '80 40 00')
    played = track(name, first, second, end)
    expected = smf(conductor, played)
    running = smf(conductor, track(name, first, (0, '43 7f'), end))
    different, coverage = compare(running, expected)
    assert not different and coverage == {'same_bytes': 0, 'events': 8, 'channel_messages': 3, 'note_on': 2}
    for reason, changed in (
            ('meta', smf(track(name, (0, 'ff 51 03 07 a1 21')), played)),
            ('payload', smf(conductor, track(name, second, first, end))),
            ('tick', smf(conductor, track(name, first, second, (13, end[1])))),
            ('status', smf(conductor, track(name, first, second, (12, '90 40 00'))))):
        assert compare(changed, expected) == ({'midi.' + reason: 1}, {})
    for malformed in (expected[:-1], expected + b'x', smf(conductor, track(name, (1, 'ff 2f 00')))):
        assert compare(malformed, malformed) == ({'invalid_report': 1}, {})


def report(native):
    ids = [90, 80, 70]
    groups = [5, 8, 9]
    node = 14 if native else 2
    lane = {'name': 'dynamic', 'shape': 'linear' if native else 'Linear',
            'unit': '' if native else 'None', 'points': [{'at': 0, 'value': 0.1}, {'at': 960, 'value': 0.8}]
            if native else [[0, 0.1], [960, 0.8]]}
    curve = [[0, 0], [1, 1]]
    expression = {'pressure': {'Piecewise': curve}, 'pan': {'Scalar': 0.2}}
    written = {'pressure': curve, 'pan': 0.2} if native else expression
    meta = {'tone_meta': {str(ids[0]): {'cc': [[1, 0.5]], 'express': written}},
            'gestures': [{'kind': 'ks', 'number': 21, 'value': 0, 'at': 0}] if native else
                        [{'Keyswitch': {'at': 0, 'key': 21}}, {'Lane': lane}]}
    if native:
        meta['lanes'] = [lane]
        meta['tone_meta'][str(ids[1])] = {'cc': [], 'express': None, 'vocal': None, 'tags': []}
    events, tones = [], []
    for i, tone in enumerate(ids):
        tick = 960 * i
        link = {'prev_tone': ids[0], 'glide': 0.012} if i == 1 else None
        atom = {'id': tone, 'pitch': {'Midi': 60 + i}, 'velocity': 0.7, 'tie_from': link}
        events.append({'Voicing': {'voicing_id': groups[i], 'at': tick, 'dur': 960, 'gate': 1, 'tones': [atom]}})
        tones.append({'tone_id': tone, 'score_tone_id': tone, 'voicing_id': groups[i],
                      'start_tick': tick, 'end_tick': tick + 960, 'onset_s': 0.5 * i,
                      'release_s': 0.5 * (i + 1), 'dur_s': 0.5, 'tie_from': deepcopy(link),
                      'velocity': 0.70000001 if native else 0.7, 'pitch_midi': 60 + i,
                      'slur': False, 'tags': [], 'articulation': None, 'lyric': '',
                      'phones': [], 'express': deepcopy(expression) if not i else None, 'vocal': {} if not i else None,
                      'bend_semitones': None, 'cc': [[1, 0.5]] if not i else []})
    pedal = {'time_s': 0, 'kind': 'control_change', 'cc': 1, 'value': 0.5}
    gestures = [{'time_s': 0, 'kind': 'keyswitch', 'key': 21}, pedal,
                {'time_s': 0.25, 'kind': 'pitch_bend', 'semitones': -0.75}]
    plan = {'name': 'line/generic', 'part': 'line', 'tones': tones, 'gestures': gestures,
            'max_voices': 1, 'release_tail_s': None, 'allocations': [[0, False], [0, True], [0, False]],
            'stolen': [{'slot': 0, 'tone_id': ids[1], 'by': ids[2], 'at': 1, 'held': False}],
            'string_plan': None, 'string_ramps': []}
    if native:
        def control(kind, value, *, at=0, tone=0, number=0, duration=0, lane='', shape='step'):
            return dict(kind=kind, at=at, number=number, value=value, duration=duration,
                        lane=lane, shape=shape, tone=tone, voice=0, takeover=0.5 if tone else -1,
                        previous=0, target=value, bias=0, endpoint=at + duration)
        lanes = [control('lane', 0.1, lane='dynamic', shape='linear'),
                 control('lane', 0.8, lane='dynamic', shape='linear', duration=0.5)]
        plan['controls'] = [control('ks', 1, number=21), *lanes, control('cc', 0.5, number=1, tone=ids[0]),
                            control('expression', 0.2, lane='pan', tone=ids[0]),
                            control('expression', 0, lane='pressure', tone=ids[0]),
                            control('expression', 1, lane='pressure', tone=ids[0], duration=0.5, shape='linear'),
                            control('bend', -0.75, at=0.25)]
    target = deepcopy(plan)
    if native:
        # The generic consumer gets a sampled pressure curve; the violin
        # gets the original knots. The next attack owns the last frame.
        steps = [control('expression', i / 34, at=0.5 * i / 34,
                         lane='pressure', tone=ids[0]) for i in range(34)]
        plan['controls'][5:7] = steps
        for controls in (plan['controls'], target['controls']):
            for sequence, event in enumerate(controls):
                event['sequence'] = sequence
        plan['controls'].sort(key=lambda event: event['at'])
    target['name'] = 'line/violin/1'
    target['string_plan'] = {'notes': []}
    for i, tone in enumerate(ids):
        tech = dict(stroke=None, contact_zone='Auto', harmonic='None', mute='Inherit',
                    vibrato_mode='Auto', string_constraint={'Required': 0}, bow_span_id=1,
                    bow_dir='Auto' if i else 'Down')
        event = {'StringTechniqueSet': {'tone_id': tone, 'technique': deepcopy(tech)}}
        target['gestures'].append({'kind': 'other', 'time_s': 0.5 * i, 'gesture': event})
        target['string_plan']['notes'].append(dict(tone_id=tone, string_idx=0, hand_position=5 + i,
                                                   bow_dir=tech['bow_dir'], bow_span_id=tech['bow_span_id'],
                                                   technique=tech))
    if native:
        ramp = control('string', 12, at=0.1, tone=ids[0], lane='vibrato_depth', duration=0.15, shape='linear')
        target['controls'].insert(-1, deepcopy(ramp))
        target['controls'].append(control('string', 5, at=0.4, tone=ids[0], lane='vibrato_rate'))
        target['controls'].append(control('string', 1, at=0.4, tone=ids[0], lane='bow_turn'))
    target['gestures'].extend([
        {'kind': 'other', 'time_s': 0.4, 'gesture': {'StringBowTurn': {'tone_id': ids[0], 'direction': 'Up'}}},
        {'kind': 'other', 'time_s': 0.4, 'gesture': {'StringLaneRamp': {
            'target': {'Tone': ids[0]}, 'param': 11, 'value': 5, 'duration_frames': 0}}}])
    target['gestures'].sort(key=lambda g: g['time_s'])
    target['string_ramps'].append(dict(at=0.1, target={'Tone': ids[0]}, param=10, value=12, duration=0.15))
    automation = dict(target_node=node, node_path='solo.instrument.dynamic', param=6, start_tick=0,
                      end_tick=960, start_s=0, end_s=0.5, from_value=0.1, to_value=0.8, smooth=False,
                      waypoints=[dict(tick=0, time_s=0, value=0.1, smooth=True),
                                 dict(tick=960, time_s=0.5, value=0.8, smooth=True)])
    return {'parts': {'line': dict(part_id='line', events=events, syllables=[])},
            'performed': {'line': plan}, 'part_performance': {'line': meta},
            'target_performances': {target['name']: target},
            'track_performances': {'solo': target['name'], 'keys': plan['name']},
            'ambiguous_parts': {'line': [target['name'], plan['name']]},
            'topology': {'tracks': [dict(track_id='solo', part_id='line', instrument_node=node),
                                    dict(track_id='keys', part_id='line', instrument_node=node + 1)],
                         'devices': [dict(node_id=node, path='solo.instrument', spec={'type_id': 'synth.string_instrument'}),
                                     dict(node_id=node + 1, path='keys.instrument', spec={'type_id': 'synth.studio'})]},
            'timeline': {'ppq': 960, 'automations': [automation],
                         'sections': [dict(start_tick=0, end_tick=2880, start_s=0, tempo={'ConstantBpm': 120})]}}


def subset(projects):
    targets = [Path('.'), Path('one.mz'), Path('set/part.mz')]
    key = projects['digest'](targets[1])
    with TemporaryDirectory() as directory:
        path = Path(directory) / 'report.json'
        path.write_text(json.dumps({'targets_by_hash': {key: {'track.velocity': 1}}}))
        skipped = Counter()
        if projects['only_failures'](targets, path, skipped) != targets[1:2] or skipped['not_selected'] != 2:
            raise AssertionError('wrong hash selection')
        for bad in ('{}', '{"targets_by_hash":{}}', '{"targets_by_hash":{"missing":{}}}',
                    '{"targets_by_hash":{"%s":{}, "%s":{}}}' % (key, key)):
            path.write_text(bad)
            try:
                projects['only_failures'](targets, path, skipped)
            except SystemExit:
                continue
            raise AssertionError('ambiguous, empty or stale hash selection')


def projection(native_expression, expression_events):
    # The second tone starts earlier than two samples from the first,
    # but all four land on frame zero. Program order wins there.
    curve = {'Piecewise': [[0, 0], [1, 1]]}
    tones = [dict(onset_s=0, release_s=4e-6, express={'pressure': curve}),
             dict(onset_s=1e-6, release_s=1, express={'pan': {'Scalar': 0.25}})]
    plan = dict(tones=tones, allocations=[[0, False], [1, False]], string_plan=None)
    expected = native_expression(plan)
    controls = [dict(kind='expression', tone=tone, voice=slot, lane=lane, sequence=i,
                     value=value, at=us * 1e-6, duration=0, takeover=-1)
                for i, (us, tone, slot, lane, value) in enumerate((
                    (0, 9, 0, 'pressure', 0), (2, 9, 0, 'pressure', 0.5),
                    (4, 9, 0, 'pressure', 1), (1, 5, 1, 'pan', 0.25)))]
    plan['controls'] = sorted(controls, key=lambda event: event['at'])
    ids = {9: 0, 5: 1}
    if expression_events(plan, ids, '') != expected:
        raise AssertionError('rounded-frame expression order lost the program sequence')
    controls[2]['sequence'], controls[3]['sequence'] = 3, 2
    if expression_events(plan, ids, '') == expected:
        raise AssertionError('emitted order must not be inferred from the expected note')
    # The tenth step differs by one ULP if interpolated at double precision.
    tones[0].update(release_s=0.5, express={'pressure': {'Piecewise': [[0.2, 0.12], [0.9, 0.93]]}})
    plan['tones'] = tones[:1]
    if native_expression(plan)[10][2][3] != 0.22890758514404297:
        raise AssertionError('stepped expression must round each operation to f32')


def clocks(lane_seconds):
    section = dict(start_tick=160, end_tick=1120, start_s=0.375,
                   tempo={'PiecewisePoints': [[0, 100, True], [960, 160, False]]})
    timeline = dict(ppq=960, sections=[section])
    # The piecewise ramp straddles the section boundary: 110 -> 125 BPM.
    expected = 0.375 + 0.127833371509885
    if lane_seconds(timeline, 400) != expected:
        raise AssertionError('piecewise lane clock ignored the section start')
    section['tempo'] = {'LinearRamp': dict(start_bpm=110, end_bpm=170)}
    if lane_seconds(timeline, 400) != expected:
        raise AssertionError('linear lane ramp used the wrong integrated endpoints')
    section['tempo'] = {'PiecewisePoints': [[160, 120, True], [1120, 120.0000000005, False]]}
    if lane_seconds(timeline, 1120) != 0.875:
        raise AssertionError('near-flat tempo segment did not use the constant branch')


def run(compare, native_expression, projects, lane_seconds, expression_events):
    projection(native_expression, expression_events)
    clocks(lane_seconds)
    subset(projects)
    implicit, expected = report(True), report(False)
    for side in (implicit, expected):
        side.update(topology={'tracks': [], 'devices': []}, target_performances={}, ambiguous_parts={},
                    track_performances={'line': 'line/generic'})
        side['timeline']['automations'] = []
    coverage = Counter()
    if compare(implicit, expected, coverage=coverage) or coverage['generic_only'] != 1:
        raise AssertionError('implicit studio track not compared')
    implicit['track_performances'].clear()
    if not compare(implicit, expected)['track.missing']:
        raise AssertionError('an absent implicit track was invented')
    implicit['track_performances']['different'] = 'line/generic'
    if not compare(implicit, expected)['track.unresolved']:
        raise AssertionError('implicit track must match the part')
    implicit['track_performances'] = {'line': 'line/generic'}
    implicit['topology']['tracks'] = [dict(track_id='other', part_id='line', instrument_node=None)]
    if not compare(implicit, expected)['track.unresolved']:
        raise AssertionError('authored topology must not get implicit tracks')

    a, b = report(True), report(False)
    before = deepcopy((a, b))
    if compare(a, b) or (a, b) != before:
        raise AssertionError('equivalent projections must compare without mutation')
    for side, value in ((a, 250.10000610351562), (b, 250.1)):
        automation = side['timeline']['automations'][0]
        automation.update(from_value=value, to_value=value)
        automation['waypoints'][0]['value'] = value
        side['performed']['line']['tones'][0]['cc'][0][1] = value / 512
        side['part_performance']['line']['tone_meta']['90']['express']['pan'] = (
            value if side is a else {'Scalar': value})
    if compare(a, b):
        raise AssertionError('short f32 serialization differs from its expanded decimal')
    # Node/parameter use-site aliases need not be the canonical device
    # name. The actual instrument and parameter routing are unchanged.
    b['timeline']['automations'][0]['node_path'] = 'solo.strings.dynamic'
    b['topology']['devices'][1]['spec']['type_id'] = 'patch.keys'
    a['topology']['devices'][1]['spec']['type_id'] = 'patch'
    for side in (a, b):
        side['timeline']['sections'][0]['end_tick'] = 480
        side['timeline']['sections'].append(dict(start_tick=480, end_tick=2880,
                                                start_s=0.25, tempo={'ConstantBpm': 120}))
    if compare(a, b):
        raise AssertionError('equivalent system aliases or a seek at a bend changed the stream')

    def different(reason, path, value):
        changed = deepcopy(a)
        row = changed
        for key in path[:-1]:
            row = row[key]
        row[path[-1]] = value
        result = compare(changed, b)
        if not result[reason]:
            raise AssertionError('missed ' + reason)

    written = ['parts', 'line', 'events', 1, 'Voicing']
    generic = ['performed', 'line']
    target = ['target_performances', 'line/violin/1']
    first = target + ['tones', 0]
    automation = ['timeline', 'automations', 0]
    different('automation.from_value', automation + ['from_value'], 250.1000213623047)
    different('automation.to_value', automation + ['to_value'], 250.1000213623047)
    different('automation.point.value', automation + ['waypoints', 0, 'value'], 250.1000213623047)
    different('generic.cc', generic + ['tones', 0, 'cc', 0, 1], 250.1000213623047 / 512)
    different('generic.velocity', generic + ['tones', 0, 'velocity'], 0.70000005)
    different('generic.expression', generic + ['tones', 0, 'express', 'pan', 'Scalar'], 0.20000002)
    different('generic.expression.payload', generic + ['controls', 4, 'value'], 0.20000002)
    different('generic.pitch_midi', generic + ['tones', 0, 'pitch_midi'], 60.0000000001)
    different('generic.gesture.payload', generic + ['gestures', 1, 'value'], 0.5000000596046448)
    different('written.gate', written + ['gate'], 0.8)
    different('written.pitch', written + ['tones', 0, 'pitch', 'Midi'], 63)
    different('written.tie', written + ['tones', 0, 'tie_from', 'prev_tone'], 70)
    different('written.gesture.payload', ['part_performance', 'line', 'gestures', 0, 'number'], 23)
    different('written.lane.value', ['part_performance', 'line', 'lanes', 0, 'points', 0, 'value'], 0.4)
    different('generic.release_s.frame', generic + ['tones', 0, 'release_s'], 0.51)
    different('generic.slot', generic + ['allocations', 0, 0], 1)
    different('generic.stolen.tone_id', generic + ['stolen', 0, 'tone_id'], 90)
    different('generic.gesture.payload', generic + ['gestures', 1, 'cc'], 11)
    different('generic.gesture.time', generic + ['gestures', 2, 'time_s'], 0.26)
    different('generic.control.gesture.payload', generic + ['controls', 0, 'number'], 22)
    different('track.origin', first + ['score_tone_id'], 80)
    different('track.voicing', first + ['voicing_id'], 8)
    different('track.onset_s.frame', first + ['onset_s'], 1 / 48000)
    different('track.velocity', first + ['velocity'], 0.3)
    different('track.pitch_midi', first + ['pitch_midi'], 61)
    different('track.glide', target + ['tones', 1, 'tie_from', 'glide'], 0.01)
    different('track.legato', target + ['allocations', 1, 1], False)
    different('track.expression', first + ['express', 'pressure', 'Piecewise', 1, 0], 0.9)
    different('track.expression', target + ['tones', 1, 'express'], {})
    different('track.vocal', target + ['tones', 1, 'vocal'], {})
    different('track.expression.duration.frame', target + ['controls', 6, 'duration'], 0.3)
    different('track.expression.payload', target + ['controls', 6, 'value'], 0.99999994)
    different('track.expression.payload', target + ['controls', 6, 'target'], 0.99999994)
    different('track.expression.shape', target + ['controls', 6, 'shape'], 'step')
    for side in (a, b):
        side['target_performances']['line/violin/1']['tones'][0].update(release_s=0.50001, dur_s=0.50001)
    ramp = a['target_performances']['line/violin/1']['controls'][6]
    ramp.update(endpoint=0.50001, value=0.9999799728393555)
    if compare(a, b):
        raise AssertionError('sub-frame cutoff must retain the rounded target on the shared end frame')
    different('track.string.payload', target + ['string_ramps', 0, 'target', 'Tone'], 80)
    typed = deepcopy(a['target_performances']['line/violin/1']['gestures'])
    typed[4], typed[5] = typed[5], typed[4]
    different('track.gesture.payload', target + ['gestures'], typed)
    different('track.gesture.payload', target + ['gestures', 4, 'gesture', 'StringBowTurn', 'tone_id'], 80)
    fingering = target + ['string_plan', 'notes', 0]
    different('track.string.bow', fingering + ['bow_dir'], 'Retake')
    different('track.string.bow', fingering + ['bow_span_id'], 11)
    different('track.string.technique', fingering + ['technique', 'string_constraint', 'Required'], 2)
    different('track.string.technique', fingering + ['technique', 'stroke'], {'Ricochet': 4})
    different('track.string.technique', fingering + ['technique', 'bow_span_id'], 12)
    a['target_performances']['line/violin/1']['string_plan']['notes'][0]['technique']['harmonic'] = {'Natural': 4}
    b['target_performances']['line/violin/1']['string_plan']['notes'][0]['technique']['harmonic'] = {'Artificial': 5}
    if not compare(a, b)['track.string.technique']:
        raise AssertionError('equal sounding partials are not equal touches')
    for side in (a, b):
        side['target_performances']['line/violin/1']['string_plan']['notes'][0]['technique']['harmonic'] = 'None'
    different('track.lane.duration', target + ['controls', 2, 'duration'], 0.4)
    different('track.target', ['track_performances', 'solo'], 'line/generic')
    different('automation.route', ['timeline', 'automations', 0, 'target_node'], 15)
    different('automation.point.time.frame', ['timeline', 'automations', 0, 'waypoints', 1, 'time_s'], 0.52)
    different('track.tone.count', target + ['tones'], a['target_performances']['line/violin/1']['tones'][:-1])
    different('track.tone.unresolved', first + ['tone_id'], 111)
    different('generic.chase', generic + ['controls', 3, 'value'], 0.7)
    bend = next(i for i, c in enumerate(a['performed']['line']['controls']) if c['kind'] == 'bend')
    different('generic.chase', generic + ['controls', bend, 'at'], 0.249)
    different('generic.expression.payload', generic + ['controls', 10, 'value'], 0.75)
    different('generic.expression.time.frame', generic + ['controls', 10, 'at'], 0.12345)
    for side in (a, b):
        side['topology']['devices'][1]['spec']['type_id'] = 'plugin'
    coverage = Counter()
    if compare(a, b, coverage=coverage) or coverage['generic_only.projected_expression'] != 1:
        raise AssertionError('generic-only plugin projection mislabeled as an observed ramp')
    # A roll can give several attacks the same written parent, while a tie
    # refers to a particular performed predecessor, never a written index.
    for side, derived in ((a, 999), (b, 999)):
        plan = side['performed']['line']
        attack, continuation, extra = plan['tones']
        extra['tone_id'] = derived
        extra['score_tone_id'] = attack['score_tone_id']
        extra['voicing_id'] = attack['voicing_id']
        extra['tie_from'] = dict(prev_tone=continuation['tone_id'], glide=0.025)
        plan['stolen'][0]['by'] = derived
    if compare(a, b):
        raise AssertionError('derived tone identity was not resolved')
    different('generic.tone_id', generic + ['tones', 2, 'tone_id'], 1000)
    different('written.voicing_id', written + ['voicing_id'], 77)
    different('written.tone_id', written + ['tones', 0, 'id'], 222)
    different('generic.tie', generic + ['tones', 2, 'tie_from', 'prev_tone'], 90)
    # An expanded kit is one authored parent in Blood's topology, and a
    # track per pad in Rust's. Both actually bind only the pad performances.
    kit, split = report(True), report(False)
    for side in (kit, split):
        pad = 'drums.snare'
        plan = deepcopy(side['performed']['line'])
        score = deepcopy(side['parts']['line'])
        score['part_id'] = plan['part'] = pad
        plan['name'] = pad + '/generic'
        side['parts'][pad] = score
        side['performed'][pad] = plan
        side['part_performance'][pad] = deepcopy(side['part_performance']['line'])
        side['track_performances'][pad] = plan['name']
        side['topology']['devices'].append(dict(node_id=30, path=pad + '.instrument',
                                                spec={'type_id': 'synth.studio'}))
    kit['topology']['tracks'].append(dict(track_id='drums', part_id='line', pads=[dict(id=pad)]))
    split['topology']['tracks'].append(dict(track_id=pad, part_id=pad, instrument_node=30))
    if compare(kit, split):
        raise AssertionError('expanded pad was not resolved to its own instrument')
    kit['track_performances']['drums'] = kit['track_performances'].pop(pad)
    kit['topology']['tracks'][-1]['instrument_node'] = None
    if not compare(kit, split)['track.missing']:
        raise AssertionError('a kit parent cannot stand in for the routed pad')
    # Two very close timestamps can land on opposite sides of a frame boundary.
    a['performed']['line']['tones'][2]['onset_s'] = 1 + (0.5 - 1e-4) / 48000
    b['performed']['line']['tones'][2]['onset_s'] = 1 + (0.5 + 1e-4) / 48000
    if not compare(a, b)['generic.onset_s.frame']:
        raise AssertionError('missed a one-frame difference')

    # 0.7 as f32 falls just *below* the frame boundary; as a decimal
    # double it would land above. A ramp lasts end_frame - start_frame.
    plan = report(False)['performed']['line']
    start = 0.5001 / 48000
    curve = {'Piecewise': [[0, 0], [0.7, 1], [1, 0]]}
    plan['tones'][0].update(onset_s=start, release_s=start + 0.5,
                            express={'expr': curve, 'aftertouch': curve})
    events = native_expression(plan, 'sampler.zones')
    ramps = [(at, duration) for at, duration, data in events if data[2] == 'expression']
    pressure = [(at, duration) for at, duration, data in events if data[2] == 'pressure']
    if ramps != [(1, 0), (1, 16799), (16800, 7200)]:
        raise AssertionError('wrong f32 knot, endpoint rounding, or takeover frame')
    if len(pressure) != 34 or any(duration or at >= 24000 for at, duration in pressure):
        raise AssertionError('zone pressure must step until the attack takes over')
    plan['tones'][1]['onset_s'] = start + 0.2 / 48000
    if native_expression(plan, 'synth.woodwind'):
        raise AssertionError('a same-frame successor owns the entire expression slot')
