"""Arrange B: an open score with a routing rail and velocity-weighted ink."""

from layers import bus_controls, button, colors, frame, rect, text


def tools(body, w, h, rail, small, song):
    row = frame(body, 'Arrange tools', 0, 0, w, h, 'PANEL')
    y = (h - 24) // 2
    button(row, 'Group: Bus', 8, y, 76 if small else 92)
    button(row, 'Score order' if small else 'Sort: Score order', 88 if small else 104, y, rail - (96 if small else 112))
    x = rail + 8
    if not small:
        text(row, 'Step', x, y + 4, 40, color='DIM')
        x += 40
    for label, width in (('‹', 22), ('Bar', 40), ('›', 22), ('Snap', 46), ('First note ›', 72)):
        button(row, label, x, y, width, label == 'Snap')
        x += width + 4
    x += 8 if small else 24
    text(row, 'Loop in', x, y + 4, 48)
    text(row, 'Out', x + 54, y + 4, 28)
    if not small:
        text(row, f"Whole piece    0.00 – {song['timeline']['total_s']:.2f} s", x + 104, y + 4, 220, color='DIM')
    x = w - (296 if small else 364)
    for label, width in (('‹', 18), ('−', 22), ('Fit', 34), ('+', 22), ('›', 18), ('Follow', 54)):
        width += 0 if small else 8
        button(row, label, x, y, width, label in ('Fit', 'Follow'))
        x += width + 4
    text(row, 'Curves', x + 4, y + 4, 46)
    text(row, 'Listen', w - 48, y + 4, 44)


def switches(parent, rail, center, small):
    side = 22 if small else 24
    button(parent, 'M', rail - 12 - 2 * side, center - side // 2, side, h=side)
    button(parent, 'S', rail - 8 - side, center - side // 2, side, h=side)


def ruler(body, w, rail, y, top, bottom, scale, song, small):
    row = frame(body, 'Form and meter', 0, y, w, top + bottom, 'PANEL')
    rect(row, 'Section rail', 0, 0, w, top, 'PLANE')
    text(row, 'E minor', 12, top // 2 - 8, 58, color='DIM')
    text(row, 'Em7', rail - 100, top // 2 - 8, 34, weight=650)
    text(row, '›', rail - 66, top // 2 - 9, 12, 14, 'DIM')
    text(row, 'Cmaj7', rail - 50, top // 2 - 8, 48, color='BLUE')
    center = top + bottom // 2
    rect(row, 'Bus header', 0, top, rail, bottom, 'RAISED')
    rect(row, 'Bus rail', 11, center, 2, bottom // 2, 'DIM', opacity=.65)
    rect(row, 'Expanded bus', 7, center - 1, 10, 2, 'DIM')
    text(row, song['tracks'][0]['output'], 24, center - 10, 70, 12, weight=650)
    text(row, '(3)' if small else '3 tracks', 91, center - 10, 26 if small else 52, color='DIM')
    bus_controls(row, rail, center, small)

    sections = {'intro': 'PLAYHEAD', 'verse': 'MINT', 'chorus': 'VIOLET', 'bridge': 'ROSE', 'outro': 'BLUE'}
    for section in song['clock']['sections']:
        name, number = section['name'], section['occurrence']
        label = name.title() + (f' {number}' if number > 1 else '')
        x = rail + round(section['start'] * scale)
        width = rail + round(section['end'] * scale) - x
        pad = 4 if small else 9
        if not section['first']:
            rect(row, 'Current section', x, 0, width - 2, top, 'PLAYHEAD', opacity=.14)
        rect(row, label, x, 0, width - 2, 2, sections[name], opacity=.8)
        text(row, label, x + pad, top // 2 - (7 if small else 8), width - pad,
             10 if small and width < 44 else 11 if small else 13, sections[name], 620)
        if not small and width > 100:
            text(row, section['start_bar'], x + width - 38, top // 2 - 7, 28, 11, 'DIM', align='right')

    meter = None
    clear_until = 0
    for bar in song['timeline']['bars']:
        x = rail + round(bar['start_tick'] * scale)
        major = (bar['bar'] - 1) % 4 == 0
        tick = 9 if major else 4
        if x >= clear_until:
            rect(row, f"Bar {bar['bar']}", x, top + bottom - tick, 1, tick, 'DIM' if major else 'EDGE')
        if major:
            ink = 'PLAYHEAD' if bar['bar'] == 1 else 'DIM'
            text(row, bar['bar'], x + 4, top + (1 if small else 4), 18, 11 if small else 12, ink, 600)
        if meter != bar['meter']:
            meter = bar['meter']
            text(row, f"{meter['beats']}/{meter['unit']}", x + (4 if small else 28),
                 top + (15 if small else 4), 24, 11 if small else 12, 'ACCENT')
            if small:
                clear_until = x + 27


def header(lane, track, i, count, rail, h, small):
    head = frame(lane, track['node'] + ' controls', 0, 0, rail, h, 'PLANE')
    center = 19 if small else 27
    if i == 0:
        rect(head, 'Selected track', 0, 0, rail, h, 'ACTIVE')
        rect(head, 'Selection', 0, 0, 3, h, 'ACCENT')
    if track['output'] == 'band_bus':
        rect(head, 'Bus rail', 11, 0, 2, center + 1 if i == 2 else h, 'DIM', opacity=.65)
        rect(head, 'Send to band_bus', 13, center, 9, 1, 'DIM')
    text(head, f'{i + 1:02}', 27, center - 8, 21, 12, colors[i], 680)
    text(head, track['node'], 51, center - (10 if small else 12), rail - 116, 15 if small else 18, weight=670)
    switches(head, rail, center, small)
    instrument = track['instrument'].removeprefix('synth.').removeprefix('sampler.').removesuffix('.synth')
    text(head, instrument, 27, 34 if small else 48, rail - 90, 12 if small else 13, 'DIM')
    quantity = f"{count} {'hits' if i == 0 else 'notes'}"
    if small:
        text(head, quantity, rail - 76, h - 24, 68, 11, 'DIM', align='right')
    else:
        text(head, quantity, 27, 70, 100, color='DIM')
    text(head, '→  ' + track['output'], 27, h - (24 if small else 34), 94, 11 if small else 12, 'DIM')
    text(head, f"{track['gain_db']:.1f} dB", rail - 70, 34 if small else h - 34, 62, color='DIM', align='right')
    rect(head, 'Track meter · idle', 27, h - 7, rail - 36, 3, 'KEY')


def drums(plot, gutter, tones, scale, h, small):
    centers = [round(h * fraction) for fraction in (.2, .5, .8)]
    for name, center in zip(('Hat', 'Snare', 'Kick'), centers):
        text(gutter, name, 5, center - 7, 36, 11, 'DIM')
        rect(plot, name + ' axis', 0, center, plot['w'], 1, 'EDGE', opacity=.5)
    for i, t in enumerate(tones):
        pitch, v = t['pitch_midi'], t['velocity']
        band = {42: 0, 46: 0, 38: 1, 36: 2}[pitch]
        x = t['start_tick'] * scale
        y = centers[band] - (3 if pitch == 46 else 0)
        width = (.95, 1.35, 1.6)[band] if small else (1.65, 2.4, 2.8)[band]
        height = round((3 + 9 * v * v + band) * (1 if small else 1.65))
        if i == 0:
            rect(plot, 'Selected kick', x - 4, y - height / 2 - 3, 8, height + 6, 'ACCENT', 3)
            rect(plot, 'Selection inset', x - 3, y - height / 2 - 2, 6, height + 4, 'KEY', 2)
        ink = 'ACCENT' if i == 0 else 'MINT'
        rect(plot, f"{t['tags'][0]} {i + 1}", x - width / 2, y - height / 2, width, height, ink,
             opacity=min(1, .16 + v * (.71 if band == 0 else .92)))


def pitch_name(pitch):
    octave, note = divmod(round(pitch), 12)
    return 'C C# D D# E F F# G G# A A# B'.split()[note] + str(octave - 1)


def notes(plot, gutter, tones, scale, h, small, i, bars):
    guitar, vocal = i == 1, i == 3
    pitches = [t['pitch_midi'] for t in tones if 'mute' not in t['tags']]
    high, low = max(pitches), min(pitches)
    top = 12 if small else 25
    bottom = h - top - (16 if guitar else 32 if vocal else 0)
    for pitch, y in ((high, top), (low, bottom)):
        text(gutter, pitch_name(pitch), 6, y - 7, 35, 11, 'DIM')
    if guitar:
        text(gutter, 'Mute', 6, h - 18, 35, 11, 'DIM')
    for n, t in enumerate(tones, 1):
        x = t['start_tick'] * scale
        width = max(1.5, (t['end_tick'] - t['start_tick']) * scale - (.6 if small else 1))
        muted = 'mute' in t['tags']
        y = h - 11 if muted else top + (bottom - top) * (high - t['pitch_midi']) / (high - low)
        height = (2 + 3 * t['velocity']) * (.75 if guitar else 1) * (1 if small else 1.55)
        name = 'Mute' if muted else pitch_name(t['pitch_midi'])
        rect(plot, f'{name} {n}', x, y - height / 2, width, height, colors[i], min(1, width / 2),
             opacity=.42 + .58 * t['velocity'])
    if vocal:
        # Two-bar lyric phrases alternate baselines. At fit width show the first refrain once.
        for j in range(2 if small else 4):
            first = 12 + j * 2
            a, b = bars[first]['start_tick'], bars[first + 1]['end_tick']
            words = [t for t in tones if a <= t['start_tick'] < b and t['lyric'] not in ('', '~')]
            text(plot, ' '.join(t['lyric'] for t in words), words[0]['start_tick'] * scale,
                 h - 33 + 15 * (j % 2), 92, 10 if small else 12, 'PEACH')


def arrange(body, w, h, song):
    small = w == 800
    rail, toolbar, form, ticks = (176, 36, 28, 32) if small else (232, 44, 36, 36)
    bars = song['timeline']['bars']
    axis = rail + 42
    scale = (w - axis) / bars[-1]['end_tick']
    tools(body, w, toolbar, rail, small, song)
    ruler(body, w, axis, toolbar, form, ticks, scale, song, small)
    start = toolbar + form + ticks
    height = (h - start) // len(song['tracks'])
    boundaries = {section['first'] for section in song['clock']['sections']}
    for i, track in enumerate(song['tracks']):
        tones = song['performed'][track['part']]['tones']
        lane = frame(body, track['node'], 0, start + height * i, w, height)
        header(lane, track, i, len(tones), rail, height, small)
        gutter = frame(lane, 'Scale', rail, 0, axis - rail, height, 'PANEL')
        plot = frame(lane, track['part'], axis, 0, w - axis, height, 'PANEL' if i == 0 else 'BASE')
        for j in range(4, len(bars), 4):
            x = round(bars[j]['start_tick'] * scale)
            rect(plot, f'Bar {j + 1}', x, 0, 1, height, 'EDGE', opacity=.52 if j in boundaries else .24)
        rect(lane, 'Lane boundary', 22 if i < 3 else 0, 0, w - (22 if i < 3 else 0), 1, 'HAIRLINE')
        if i == 0:
            drums(plot, gutter, tones, scale, height, small)
        else:
            notes(plot, gutter, tones, scale, height, small, i, bars)
    rect(body, 'Playhead at 01:01', axis, toolbar + form, 2, h - toolbar - form, 'PLAYHEAD')
    rect(body, 'Playhead cap', axis - 3, toolbar + form, 8, 5, 'PLAYHEAD', 1)
