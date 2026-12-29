"""Small Bleed node.create_tree vocabulary shared by the Arrange studies."""
from pathlib import Path
import re

ROOT = Path(__file__).resolve().parents[2]
colors = ('MINT', 'BLUE', 'VIOLET', 'PEACH')


def palette():
    style = (ROOT / 'pkg/desk/src/style.blood').read_text()
    values = dict(re.findall(r'priv const (\w+): u32 = 0x([\da-fA-F]{6})\b', style))
    # The third and fourth track colours are literals in Desk's family().
    family = style.split('priv fn family(', 1)[1].split('\n}', 1)[0]
    for index, name in enumerate(colors[2:], 2):
        values[name] = re.search(rf'{index} => 0x([\da-fA-F]{{6}})', family)[1]
    return {'Desk/' + name: '#' + value for name, value in values.items()}


def frame(parent, name, x, y, w, h, fill='BASE', radius=0):
    node = dict(kind='frame', name=name, x=x, y=y, w=w, h=h, fill='Desk/' + fill,
                radius=radius, clip=True, children=[])
    if parent is not None:
        parent['children'].append(node)
    return node


def rect(parent, name, x, y, w, h, fill, radius=0, opacity=1):
    parent['children'].append(dict(kind='rect', name=name, x=x, y=y, w=w, h=h,
                                   fill='Desk/' + fill, radius=radius, opacity=opacity))


def text(parent, label, x, y, w, size=12, color='INK', weight=500, align='left'):
    # Bleed resolves a named fill to a bound variable; `color` takes literal RGB.
    parent['children'].append(dict(kind='text', name=str(label), text=str(label),
                                   x=x, y=y, w=w, h=round(1.25 * size + 1), font='Inter',
                                   size=size, weight=weight, fill='Desk/' + color, align=align))


def button(parent, label, x, y, w, active=False, h=24):
    control = frame(parent, label, x, y, w, h, 'ACTIVE' if active else 'RAISED', 4)
    text(control, label, 0, (h - 16) // 2, w, 12, 'ACCENT' if active else 'INK', 550, 'center')
    return control


metrics = {'Type/Small': 12, 'Type/Control': 13, 'Type/Title': 16, 'Space/Unit': 4,
           'Control/Compact': 24, 'Control/Height': 28, 'Control/Radius': 4}


def components():
    board = frame(None, 'Components', 0, 0, 800, 176, 'PANEL')
    text(board, 'Desk controls', 16, 12, 160, 16, weight=650)
    text(board, 'Inter   /   12 compact   ·   13 standard   ·   16 title      /      4 px grid', 188, 15, 560, color='DIM')
    for i, (state, fill) in enumerate((('Rest', 'RAISED'), ('Hover', 'HOVER'), ('Pressed', 'PRESSED'),
                                       ('Selected', 'ACTIVE'), ('Playback', 'LIME'))):
        x = 16 + 156 * i
        text(board, state, x, 52, 140, color='DIM')
        control = frame(board, state, x, 76, 140, metrics['Control/Height'], fill, metrics['Control/Radius'])
        color = {'ACTIVE': 'ACCENT', 'LIME': 'KEY'}.get(fill, 'INK')
        text(control, 'Play' if fill == 'LIME' else 'Follow', 0, 5, 140, 13, color, 600, 'center')
    for i, (label, ink) in enumerate((('Selection', 'ACCENT'), ('Playhead', 'PLAYHEAD'), ('Play', 'LIME'),
                                      ('Warning', 'AMBER'), ('Error', 'ROSE'))):
        rect(board, label, 16 + i * 156, 132, 12, 12, ink, 3)
        text(board, label, 36 + i * 156, 130, 116)
    return board


def header(page, w, song):
    small = w == 800
    nav = frame(page, 'Workspaces', 0, 0, w, 36, 'PANEL')
    for i, half in enumerate((4, 10, 6, 8, 3)):
        rect(nav, 'Mark', 9 + i * 5, 18 - half, 3, 2 * half, 'LIME')
    text(nav, 'BMZ', 39, 8, 42, 16, weight=730)
    rect(nav, 'Divider', 86, 10, 1, 16, 'EDGE')
    text(nav, song['piece'], 94, 9, 84, 13, weight=600)
    x = 178 if small else 324
    for i, (name, width) in enumerate(zip(('Arrange', 'Source', 'Mix', 'Review', 'Sketch', 'Keys', 'Library', 'Record'),
                                         (72, 60, 40, 60, 57, 44, 62, 61)), 1):
        width += 0 if small else 44
        if i == 1:
            rect(nav, 'Active workspace', x, 0, width, 36, 'ACTIVE')
            rect(nav, 'Underline', x, 34, width, 2, 'ACCENT')
        text(nav, name if small else f'{i}   {name}', x, 10, width, 12 if small else 13,
             'INK' if i == 1 else 'DIM', 600 if i == 1 else 500, 'center')
        x += width
    button(nav, 'Go to' if small else 'Go to    Ctrl+P', w - (142 if small else 190), 5, 62 if small else 110, h=26)
    button(nav, 'Reopen', w - 74, 5, 66, h=26)

    bar = frame(page, 'Transport', 0, 36, w, 46, 'PLANE')
    button(bar, '|‹', 10, 7, 32, h=32)
    play = frame(bar, 'Play', 50, 7, 84, 32, 'LIME', 4)
    text(play, 'Play', 10, 7, 74, 14, 'KEY', 720, 'center')
    play['children'].append(dict(kind='vector', name='Start', x=15, y=10, w=10, h=12,
                                 path='M0 0 L10 6 L0 12 Z', fill='Desk/KEY'))
    button(bar, 'Loop', 142, 7, 52 if small else 74, h=32)
    clock = frame(bar, 'Position', 202 if small else 230, 5, 138 if small else 240, 36, 'KEY', 4)
    text(clock, '01:01', 12, 5, 66, 20, 'PLAYHEAD', 680)
    text(clock, '00:00' if small else '00:00  /  01:40', 87, 10, clock['w'] - 90, 12)
    x = 352 if small else 488
    text(bar, f"{song['bpm']:g} BPM", x, 5, 70, 13, weight=620)
    text(bar, '4/4', x, 24, 60, color='DIM')
    button(bar, '›', x + 80, 9, 28, h=28)
    text(bar, 'Intro', x + 120, 4, 70, 14, weight=600)
    text(bar, 'Play once' if small else 'Section 1 of 8  ·  Play once', x + 120, 24, 180, color='DIM')
    x = w - (198 if small else 348)
    text(bar, 'Saved mix', x, 5, 108, 13)
    text(bar, 'Stopped · silent', x, 24, 105, color='BLUE')
    for i in range(10 if small else 20):
        for y in (16, 24):
            rect(bar, 'Idle meter', x + (106 if small else 172) + 8 * i, y, 7, 5, 'EDGE')


def bus_controls(row, rail, center, small):
    side = 42 if small else 60
    x = rail - 2 * side - 10
    button(row, 'M bus' if small else 'Mute bus', x, center - 11, side, h=22)
    button(row, 'S bus' if small else 'Solo bus', x + side + 4, center - 11, side, h=22)
    rect(row, 'Bus meter · idle', 26, center + 9, x - 34, 3, 'KEY')


def study(name, arrange, w, h, song):
    page = frame(None, name, 0, 0, w, h)
    header(page, w, song)
    body = frame(page, 'Arrange', 0, 82, w, h - 144)
    arrange(body, w, h - 144, song)
    selection = frame(page, 'Selection', 0, h - 62, w, 34, 'PLANE')
    rect(selection, 'Selected track', 0, 0, 176, 34, 'ACTIVE')
    text(selection, 'kit', 14, 8, 86, 14, 'INK', 650)
    text(selection, '↑     ↓', 120, 7, 54, 14, 'ACCENT')
    text(selection, '‹    ›', 188, 6, 42, 15)
    text(selection, 'Kick · bar 5   /   1 of 608   ·   MIDI 36   ·   L30', 234, 9, 274)
    source_w = 62 if w == 800 else 114
    button(selection, 'Source' if w == 800 else 'Trace to source', w - 224 - source_w, 5, source_w)
    for label, offset, width in [('Bus', 218, 40), ('Mix', 172, 40), ('Level   −2.0 dB', 126, 118)]:
        button(selection, label, w - offset, 5, width)
    status = frame(page, 'Status', 0, h - 28, w, 28, 'PANEL')
    text(status, 'Saved   ·   4 tracks   ·   52 bars', 10, 6, 204, color='DIM')
    text(status, 'Group: Bus     Sort: Score order', 222, 6, 224, color='DIM')
    text(status, 'Vocals       Health', w - 142, 6, 132, color='DIM', align='right')
    return page
