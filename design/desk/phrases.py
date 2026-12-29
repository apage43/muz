from bisect import bisect_right

from layers import bus_controls, button, colors, frame, rect, text


def _tools(body, w, h, rail, small):
    tools = frame(body, 'Arrange tools', 0, 0, w, h, 'PANEL')
    y = (h - 24) // 2
    half = rail // 2
    button(tools, 'Group: Bus', 6, y, half - 8)
    button(tools, 'Sort: Score', half + 2, y, half - 8)
    x = rail + 10
    if not small:
        text(tools, 'Step', x, y + 4, 38, color='DIM')
        x += 40
    for label, width in [('‹', 24), ('Bar', 48), ('›', 24), ('Snap', 48)]:
        button(tools, label, x, y, width, label == 'Snap')
        x += width + 4
    rect(tools, 'Loop divider', x + 4, y + 3, 1, 18, 'EDGE')
    button(tools, 'Loop in', x + 14, y, 58)
    button(tools, 'Out', x + 76, y, 38)
    if not small:
        text(tools, 'Whole piece   ·   52 bars', x + 134, y + 4, 176, color='DIM')
    x = w - 6
    for label, width in [('Listen', 52), ('Curves', 58), ('Follow', 56),
                         ('›', 24), ('+', 24), ('Fit', 36), ('−', 24), ('‹', 24)]:
        x -= width
        button(tools, label, x, y, width, label in ('Follow', 'Fit'))
        x -= 12 if label == 'Follow' else 4


def _map(body, w, rail, top, sections, bars, px, small):
    mh, hh, rh = (28, 23, 27) if small else (34, 28, 32)
    ribbon = frame(body, 'Song map', 0, top, w, mh, 'PLANE')
    text(ribbon, 'Song map', 10, (mh - 15) // 2, 76, 12, 'INK', 600)
    button(ribbon, 'First note', rail - 84, (mh - 22) // 2, 78, h=22)
    for s in sections:
        name = s['name'].title()
        if s['occurrence'] > 1:
            name += f" {s['occurrence']}"
        x = px(s['start'])
        width = px(s['end']) - x
        fill = {'intro': 'PANEL', 'chorus': 'RAISED', 'bridge': 'PANEL'}.get(s['name'], 'PLANE')
        ink = {'intro': 'PLAYHEAD', 'bridge': 'ROSE'}.get(s['name'], 'INK')
        rect(ribbon, name, rail + x, 0, width - 1, mh, fill)
        if not s['first']:
            rect(ribbon, 'Current section', rail + x, 0, width - 1, mh, 'PLAYHEAD', opacity=.14)
        rect(ribbon, 'Boundary', rail + x - 1, 0, 1, mh, 'BASE')
        text(ribbon, name, rail + x, (mh - 15) // 2, width - 1, 10 if small and width < 44 else 11 if small else 13, ink, 600, 'center')

    harmony = frame(body, 'Harmonic context', 0, top + mh, w, hh, 'PANEL')
    y = (hh - 15) // 2
    text(harmony, 'Harmony', 10, y, 72, color='DIM')
    text(harmony, 'E minor', rail - 86, y, 76, 12, 'INK', 600, 'right')
    text(harmony, 'Now', rail + 10, y, 32, color='DIM')
    text(harmony, 'Em7', rail + 45, y, 33, 12, 'INK', 650)
    text(harmony, '›', rail + 82, y - 2, 14, 14, 'DIM')
    text(harmony, 'Cmaj7', rail + 100, y, 46, 12, 'BLUE', 600)
    text(harmony, 'bar 2', rail + 147, y, 42, color='DIM')
    text(harmony, 'Meter source  ›', w - 128, y, 116, 12, 'DIM', 500, 'right')

    ruler_y = top + mh + hh
    ruler = frame(body, 'Group and bar ruler', 0, ruler_y, w, rh, 'BASE')
    rect(ruler, 'Bus header', 0, 0, rail, rh, 'RAISED')
    button(ruler, '−', 4, (rh - 20) // 2, 18, h=20)
    text(ruler, 'band_bus', 26, rh // 2 - 9, 64, 12, 'INK', 650)
    text(ruler, '(3)' if small else '3 tracks', 90, rh // 2 - 9, 28 if small else 52, 11, 'DIM')
    bus_controls(ruler, rail, rh // 2, small)
    for i, bar in enumerate(bars):
        x = rail + px(bar['start_tick'])
        major = i % 4 == 0
        tick = 9 if major else 5
        rect(ruler, 'Bar tick', x, rh - tick, 1, tick, 'DIM' if major else 'EDGE')
        if major:
            y = (rh - 14) // 2 - 1
            text(ruler, str(bar['bar']), x + 4, y, 18, 11, 'INK', 600)
            if not i or bar['meter'] != bars[i - 1]['meter']:
                meter = bar['meter']
                text(ruler, f"{meter['beats']}/{meter['unit']}", x + (22 if small else 28), y, 22, 10 if small else 11, 'ACCENT', 600)
    return ruler_y, ruler_y + rh


def _switches(parent, rail, y):
    button(parent, 'M', rail - 55, y, 22, h=21)
    button(parent, 'S', rail - 29, y, 22, h=21)


def _header(lane, rail, h, track, index, count, small):
    header = frame(lane, 'Track controls', 0, 0, rail, h, 'ACTIVE' if not index else 'PLANE')
    if track['output'] == 'band_bus':
        rect(header, 'Bus branch', 6, 0, 1, h if index < 2 else 18, 'DIM')
        rect(header, 'Bus join', 6, 17, 7, 1, 'DIM')
    rect(header, 'Track color', 12, 8, 3, h - 16, colors[index], 1)
    text(header, track['node'], 23, 7, rail - 82, 14, 'INK', 650)
    _switches(header, rail, 6)
    instrument = track['instrument'].split('(')[0].split('.')[-1]
    text(header, instrument, 23, 31, rail - 88, 11 if small else 12, 'DIM')
    text(header, f"{track['gain_db']:.1f} dB", rail - 65, 31, 57, 11 if small else 12, 'INK', 500, 'right')
    if not small:
        text(header, f'{count} events', 23, 53, rail - 33, 12, 'DIM')
    text(header, 'Out  ›', 23, h - 23, 36, 11, 'DIM')
    text(header, track['output'], 60, h - 23, rail - 68, 11, 'INK')
    rect(header, 'Track meter · idle', 23, h - 6, rail - 32, 3, 'KEY')


def _phrase(grid, gutter, track, section, tones, limits, px, h, color, small):
    x = px(section['start'])
    width = px(section['end']) - x
    margin = 5 if small else 10
    height = h - 2 * margin
    part = track['part']
    name = f"{part} / {section['name']} {section['occurrence']}"
    clip = frame(grid, name, x, margin, width, height, 'BASE')
    gap = 1 if small else 2
    rect(clip, 'Region', 0, 0, width - gap, height, color, 3, .14)
    cap = 3 if small else 22
    rect(clip, 'Part strip', 0, 0, width - gap, cap, color, 2, .64 if small else .17)
    if not small:
        text(clip, part, 7, 4, width - 12, 11, color, 600)
        if width > 120:
            text(clip, str(len(tones)), width - 45, 4, 35, 11, color, 500, 'right')
    if section['bars'] > 4:
        rect(clip, 'Four bars', width // 2, cap, 1, height - cap, color, opacity=.18)

    if track['node'] == 'kit':
        step = (height - cap) / 3
        for row in range(3):
            mid = round(cap + (row + .5) * step)
            rect(clip, 'Drum axis', 0, mid, width - gap, 1, color, opacity=.2)
            if section['first'] == 4:
                text(gutter, ('Hat', 'Snare', 'Kick')[row], 0, margin + mid - 7, 40, 11, 'DIM', 500, 'right')
        for t in tones:
            pitch = t['pitch_midi']
            row = 2 if pitch == 36 else 1 if pitch == 38 else 0
            dx = max(0, px(t['start_tick']) - x)
            mid = round(cap + (row + .5) * step)
            strength = min(1, t['velocity'])
            size = round(step * (.2 + .38 * strength))
            rect(clip, ('Hat', 'Snare', 'Kick')[row], dx, mid - size // 2, 1 if small else 2,
                 size, color, opacity=.42 + strength * .58)
        return

    vocal = track['node'] == 'vocal'
    cue_space = (18 if small else 38) if vocal else 0
    low, high = limits
    pad = 6 if small else 12
    note_h = 3 if small else 6
    reach = height - cap - 2 * pad - cue_space - note_h
    for t in tones:
        pitch = t['pitch_midi']
        dy = round(reach * (high - pitch) / (high - low))
        start = px(t['start_tick'])
        length = max(2, px(t['end_tick']) - start - 1)
        rect(clip, f'MIDI {pitch:g}', start - x, cap + pad + dy, length, note_h,
             color, 1, .68 + .32 * min(1, t['velocity']))
    if vocal:
        words = [t['lyric'] for t in tones if t['lyric'] and t['lyric'] != '~']
        for i in range(1 if small else 4):
            cue = ' '.join(words[i * 3:i * 3 + 3])
            text(clip, cue, 5 + (i // 2) * (width // 2), height - cue_space + 16 * (i % 2),
                 (width if small else width // 2) - 8, 11, 'INK')


def arrange(body, w, h, song):
    small = w < 1000
    rail, tools_h = (218, 34) if small else (278, 40)
    sections = song['clock']['sections']
    bars = song['timeline']['bars']
    scale = (w - rail) / bars[-1]['end_tick']

    def px(tick):
        return round(tick * scale)

    _tools(body, w, tools_h, rail - 48, small)
    ruler, top = _map(body, w, rail, tools_h, sections, bars, px, small)
    starts = [s['start'] for s in sections]
    # Keep humanized downbeats attached to their written phrase.
    tolerance = (bars[0]['end_tick'] - bars[0]['start_tick']) // 100
    tracks = song['tracks']
    for i, track in enumerate(tracks):
        y = top + (h - top) * i // len(tracks)
        height = top + (h - top) * (i + 1) // len(tracks) - y - 1
        lane = frame(body, track['node'], 0, y, w, height, 'BASE')
        grid = frame(lane, 'Performed notes', rail, 0, w - rail, height, 'PANEL' if not i else 'BASE')
        for j, bar in enumerate(bars):
            if not j % 2:
                major = bar['start_tick'] in starts
                rect(grid, 'Section' if major else 'Beat grid', px(bar['start_tick']), 0,
                     1, height, 'EDGE' if major else 'HAIRLINE', opacity=1 if not j % 4 else .45)
        tones = song['performed'][track['part']]['tones']
        _header(lane, rail - 48, height, track, i, len(tones), small)
        gutter = frame(lane, 'Scale', rail - 48, 0, 48, height, 'PANEL')
        grouped = [[] for _ in sections]
        for t in tones:
            grouped[bisect_right(starts, t['start_tick'] + tolerance) - 1].append(t)
        limits = min(t['pitch_midi'] for t in tones), max(t['pitch_midi'] for t in tones)
        for s, notes in zip(sections, grouped):
            if notes:
                _phrase(grid, gutter, track, s, notes, limits, px, height, colors[i], small)
        if not i:
            kick = min(t['start_tick'] for t in tones if t['pitch_midi'] == 36)
            cap, edge = (3, 5) if small else (22, 10)
            mid = round(edge + cap + (height - edge * 2 - cap) * 5 / 6)
            rect(grid, 'Selected kick', px(kick) - 4, mid - 7, 9, 15, 'ACCENT', 3)
            rect(grid, 'Selection inset', px(kick) - 2, mid - 5, 5, 11, 'KEY', 1)
            rect(grid, 'Kick onset', px(kick), mid - 4, 1, 9, 'INK')
        rect(body, 'Lane edge', 0, y + height, w, 1, 'HAIRLINE')
    rect(body, 'Playhead · 01:01', rail, ruler, 1, h - ruler, 'PLAYHEAD')
    rect(body, 'Playhead cap', rail - 3, ruler, 7, 5, 'PLAYHEAD', 1)
