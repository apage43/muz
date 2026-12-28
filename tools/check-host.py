#!/usr/bin/env python3
"""Exercise real worker ABIs only with the two locally built test modules."""
import argparse
import contextlib
import ctypes as ct
import json
import math
import os
from pathlib import Path
import runpy
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import time

WIRE = 0x424D5A4800000002
COMMAND = struct.Struct('<5QdQ3d2Q2I6Q')
REPLY = struct.Struct('<10Q')
EVENT = struct.Struct('<3Qq2Qd')
SCAN, OPEN, SET, LOAD, CAPTURE, BLOCK, STOP, RESTART, SHOW, HIDE, STATUS, CLOSE, PIN, OPEN_PINNED, SETTLE, PREVIEW = range(1, 17)


def receive(sock, count):
    data = bytearray(count)
    view = memoryview(data)
    while view:
        n = sock.recv_into(view)
        if not n:
            raise EOFError('plugin worker exited early')
        view = view[n:]
    return data


class Client:
    def __init__(self, sock):
        self.sock = sock
        self.closed = False

    def call(self, op, path='', key='', state=b'', value=0., events=(), samples=(), side=(), parent=0,
             frame=0, reject=None):
        path, key = os.fsencode(path), key.encode()
        frames = len(samples) // 2
        assert not side or len(side) == len(samples)
        header = COMMAND.pack(WIRE, op, 48000, 1, parent, value, frame, 2., 97., 0., 7, 8, 1, 0,
                              len(path), len(key), len(state), len(events), frames, len(side) // 2)
        payload = b''.join(EVENT.pack(*e) for e in events)
        self.sock.sendall(header + path + key + state + payload + struct.pack(f'<{len(samples) + len(side)}f', *samples, *side))
        magic, failed, text, size, n, latency, tail, lost, restarts, flags = REPLY.unpack(receive(self.sock, REPLY.size))
        assert magic == WIRE and n <= frames and text <= 32 << 20 and size <= 256 << 20
        pcm = struct.unpack(f'<{n * 2}f', receive(self.sock, n * 8))
        message = receive(self.sock, text).decode()
        self.state = bytes(receive(self.sock, size))
        self.latency, self.tail, self.lost, self.restarts = latency, tail, lost, restarts
        self.visible, self.dirty = flags & 1, flags & 2
        self.closed = op in (SCAN, CLOSE) or (op in (OPEN, PIN, OPEN_PINNED) and failed)
        if reject:
            assert failed and reject.lower() in message.lower(), message
            return
        assert not failed and n == frames, (op, message)
        return json.loads(message) if text else pcm


@contextlib.contextmanager
def worker(binary, fault='', display=False, module_path=None):
    env = {'LC_ALL': 'C.UTF-8', 'BMZ_PROBE_FAULT': fault}
    if module_path is not None:
        env['BMZ_PROBE_PATH'] = str(module_path)
    if display:
        for name in ('DISPLAY', 'XAUTHORITY', 'HOME'):
            if name in os.environ:
                env[name] = os.environ[name]
    with contextlib.ExitStack() as stack:
        local, child = socket.socketpair()
        stack.enter_context(local)
        stack.enter_context(child)
        local.settimeout(5)
        actions = [(os.POSIX_SPAWN_DUP2, child.fileno(), 3),
                   (os.POSIX_SPAWN_OPEN, 0, '/dev/null', os.O_RDONLY, 0),
                   (os.POSIX_SPAWN_OPEN, 1, '/dev/null', os.O_WRONLY, 0)]
        pid = os.posix_spawn(binary, [str(binary)], env, file_actions=actions, setpgroup=0)
        child.close()
        client = Client(local)
        try:
            yield client
            if not client.closed:
                client.call(CLOSE)
            assert local.recv(1) == b''
            _, status = os.waitpid(pid, 0)
            pid = None
            assert os.waitstatus_to_exitcode(status) == 0, status
        finally:
            if pid is not None:
                with contextlib.suppress(ProcessLookupError):
                    os.killpg(pid, signal.SIGKILL)
                os.waitpid(pid, 0)


def sealed_module(binary, plugin, cid, root):
    # Pause after the exact image reaches the controller. Neither overwriting
    # the original inode nor replacing the module name may affect dlopen.
    vst = plugin.is_dir()
    leaf = Path('Contents/x86_64-linux/Probe.so') if vst else Path()
    source = plugin / leaf
    target = Path(root) / plugin.name / leaf
    target.parent.mkdir(parents=True, exist_ok=True)
    original = source.read_bytes()
    for replace in (False, True):
        target.write_bytes(original)
        with worker(binary, module_path=target) as c:
            c.call(PIN, target, parent=len(original))
            assert c.state == original
            if replace:
                target.unlink()
            target.write_bytes(b'not a loadable plugin')
            info = c.call(OPEN_PINNED, key=cid)
            assert info['id'] == cid and info['name'] == 'Probe Synth'
            c.call(STOP)
            c.call(RESTART)
            assert c.restarts == 1


def instrument(binary, plugin, cid):
    def event(kind, offset, value, ident=0, note=91):
        return kind, offset, 69, note, 0, ident, value

    with worker(binary, 'transport') as c:
        info = c.call(OPEN, plugin, cid)
        assert info['instrument'] and info['note_input'] and info['note_expression'] and info['midi']
        assert info['editor'] and info['offline'] and c.tail == 32
        assert info['inputs'] == 0 and info['outputs'] == 1 and info['id'] == cid
        for key in ('p7', '7', '#0', 'Gain', 'g-ain'):
            info = c.call(SET, key=key, value=.75)
            assert info['params'][0]['value'] == .75 and not c.dirty
        c.call(SET, key='missing', reject='unknown')
        events = [event(1, 3, 1.), event(12, 5, .5), event(7, 7, .25), event(4, 9, 0, 1),
                  event(4, 12, 127, 1), event(6, 13, 12), event(5, 14, 12288), event(2, 17, 0.)]
        pcm = c.call(BLOCK, samples=[0.] * 46, events=events)
        assert not c.lost and pcm[::2] == pcm[1::2] and not any(pcm[:6] + pcm[34:])
        phase = 0.
        for i in range(3, 17):
            pitch = 0 if i < 13 else 12 if i == 13 else 13
            phase += 440 / 48000 * (2 ** (pitch / 12))
            pressure = .5 if plugin.suffix == '.clap' and i >= 5 else 1.
            gain = .75 * pressure * (1. if i < 7 else .25) * (0. if 9 <= i < 12 else 1.)
            assert math.isclose(pcm[2 * i], gain * math.sin(math.tau * phase), abs_tol=1e-6), (i, pcm)
        c.call(BLOCK, samples=[0.] * 8, events=[event(3, 0, .2, 9999, -1)])
        assert c.lost == 1
        c.call(BLOCK, samples=[0.] * 16, events=[event(1, 1, 1.)])
        c.call(STOP)
        c.call(RESTART)
        assert c.restarts == 1 and not any(c.call(BLOCK, samples=[0.] * 512))
        c.call(BLOCK, samples=[0.] * 8, events=[event(1, 4, 1.)], reject='event')
    with worker(binary, 'restart') as c:
        c.call(OPEN, plugin, cid)
        c.call(BLOCK, samples=[0.] * 2)
        c.call(BLOCK, samples=[0.] * 2)
        assert c.restarts == 1


def effect(binary, plugin, cid):
    with worker(binary, 'latency') as c:
        info = c.call(OPEN, plugin, 'Probe Effect')
        assert info['id'] == cid and info['inputs'] == 2 and info['sidechains'] == 1
        assert not info['instrument'] and c.latency == 19 and c.tail == 32
        assert [(p['input'], p['main'], p['channels']) for p in info['ports']] == [
            (True, True, 2), (True, False, 2), (False, True, 2)]
        main, side = [.25, -.5] * 16, [.5, .25] * 16
        pcm = c.call(BLOCK, samples=main, side=side, events=[(3, 5, 0, -1, 0, 7, .25)])
        assert pcm == (.25, -.1875) * 5 + (.1875, -.0625) * 11, pcm
        c.call(CAPTURE)
        state = c.state
        assert state == (b'MZV3\x10\0\0\0' if plugin.suffix == '.vst3' else b'') + struct.pack('<dd', .25, 0.)
        c.call(SET, key='Mode', value=1.)
        assert c.call(BLOCK, samples=main) == (-.0625, .125) * 16
        c.call(LOAD, state=state)
        assert c.call(BLOCK, samples=main) == (.0625, -.125) * 16
        c.call(LOAD, state=b'bad', reject='state')
    with worker(binary) as c:
        c.call(OPEN, plugin, cid, state=state)
        c.call(CAPTURE)
        assert c.state == state
    with worker(binary, 'settle') as c:
        assert c.call(OPEN, plugin, cid)['latency'] == 39
        c.call(SET, key='Gain', value=.75)
        info = c.call(SETTLE)
        assert c.latency == info['latency'] == 6 and info['params'][0]['value'] == .75
        impulse = c.call(BLOCK, samples=[1., -.5] + [0.] * 30)
        assert impulse == (0.,) * 12 + (.75, -.375) + (0.,) * 18, impulse
    with worker(binary, 'unsettled') as c:
        c.call(OPEN, plugin, cid)
        c.call(SETTLE, reject='did not settle')


def discrete(binary, plugin, cid):
    # SET, controller metadata, snapshots and the worker's native event wire
    # use [0,1], even for a score lane with five distinct choices.
    with worker(binary) as c:
        info = c.call(OPEN, plugin, cid, state=struct.pack('<dd', .5, .25))
        mode = info['params'][1]
        assert (mode['min'], mode['max'], mode['value'], mode['normalized_steps']) == (0, 1, .25, 4), mode
        c.call(SET, key='p8', value=.375)
        c.call(CAPTURE)
        state = c.state
        assert state == b'MZV3\x10\0\0\0' + struct.pack('<dd', .5, .375)
        assert c.call(SET, key='Mode', value=2.)['params'][1]['value'] == 1
        c.call(LOAD, state=b'MZV3', reject='truncated')
        c.call(LOAD, state=state)
        c.call(STOP)
        mode = c.call(RESTART)['params'][1]
        assert mode['value'] == .375 and mode['normalized_steps'] == 4
        pcm = c.call(BLOCK, samples=[1., -.5] * 7, events=[(3, 2, 0, -1, 0, 8, .5), (3, 6, 0, -1, 0, 8, .75)])
        assert pcm == (.125, -.0625) * 2 + (0., 0.) * 4 + (-.25, .125) and not c.lost, pcm
        c.call(CAPTURE)
        assert c.state == b'MZV3\x10\0\0\0' + struct.pack('<dd', .5, .75)


def live_preview(binary, plugin, cid):
    # A plugin-originated edit during processing must reach a separately
    # prepared playback instance without Stop, Capture or a preset file.
    with worker(binary, 'edit') as c, worker(binary) as playback:
        c.call(OPEN, plugin, cid)
        c.call(PREVIEW)
        assert not c.state and not c.dirty
        samples = [.5, -.25] * 16
        before = c.call(BLOCK, samples=samples)
        assert before == (.25, -.125) * 16
        info = c.call(PREVIEW)
        assert c.dirty and info['params'][0]['value'] == .25
        state = c.state
        playback.call(OPEN, plugin, cid)
        playback.call(LOAD, state=state)
        playback.call(SETTLE)
        after = playback.call(BLOCK, samples=samples)
        assert after == (.125, -.0625) * 16
        assert c.call(BLOCK, samples=samples, frame=16) == after
        c.call(PREVIEW)
        assert c.dirty and not c.state, 'unchanged editor serialized its state again'
        c.call(STOP)
        c.call(CAPTURE)
        assert not c.dirty and c.state == state


def editor(binary, plugin):
    # Optional X11 qualification: obtain a real foreign parent, attach, send
    # an input event to the plugin window and observe its state via the ABI.
    x = ct.CDLL('libX11.so.6')
    ptr, xid = ct.c_void_p, ct.c_ulong
    x.XOpenDisplay.restype = ptr
    x.XDefaultRootWindow.restype = xid
    x.XCreateSimpleWindow.restype = xid
    display = ptr(x.XOpenDisplay(None))
    assert display.value, 'no X11 display'
    root = xid(x.XDefaultRootWindow(display))
    parent = xid(x.XCreateSimpleWindow(display, root, 0, 0, 300, 80, 0, 0, 0))
    x.XMapWindow(display, parent)
    x.XSync(display, 0)
    try:
        with worker(binary, display=True) as c:
            c.call(OPEN, plugin)
            c.call(SHOW)
            assert c.visible
            c.call(HIDE)
            assert not c.visible
            c.call(SHOW, parent=parent.value)
            assert c.visible
            children, n = ct.POINTER(xid)(), ct.c_uint()
            assert x.XQueryTree(display, parent, ct.byref(xid()), ct.byref(xid()), ct.byref(children), ct.byref(n)) and n.value == 1
            child = xid(children[0])
            x.XFree(children)
            for pos in (225, 75):
                # XButtonEvent is the prefix of XEvent on Linux x86-64.
                data = ct.create_string_buffer(192)
                struct.pack_into('@iLiPLLLLiiiiIIi', data, 0, 4, 0, 1, display.value, child.value, root.value, 0, 0,
                                 pos, 10, pos, 10, 0, 1, 1)
                assert x.XSendEvent(display, child, False, 1 << 2, ct.byref(data))
                x.XSync(display, 0)
                until = time.monotonic() + 1
                while time.monotonic() < until:
                    info = c.call(PREVIEW)
                    if c.state:
                        break
                    time.sleep(.01)
                assert c.visible and c.dirty and c.state
                assert info['params'][0]['value'] == pos / 300
                with worker(binary) as playback:
                    playback.call(OPEN, plugin)
                    playback.call(LOAD, state=c.state)
                    playback.call(SETTLE)
                    pcm = playback.call(BLOCK, events=[(1, 0, 69, 1, 0, 0, 1.)], samples=[0.] * 64)
                    assert math.isclose(pcm[0], pos / 300 * math.sin(math.tau * 440 / 48000), abs_tol=1e-6)
            c.call(STOP)
            c.call(HIDE)
            assert not c.visible and c.dirty
            c.call(CAPTURE)
            assert not c.dirty and struct.unpack('<dd', c.state[-16:]) == (.25, 0.)
    finally:
        x.XDestroyWindow(display, parent)
        x.XCloseDisplay(display)


def desk_editor(exe, plugin):
    # Share the window qualification's private X server and child tracking.
    # No key or pointer operation is ever sent to an attended display.
    argv = sys.argv
    try:
        sys.argv = [argv[0], str(exe)]
        helpers = runpy.run_path(str(Path(__file__).with_name('check-windows.py')))
    finally:
        sys.argv = argv
    until = helpers['until']
    with tempfile.TemporaryDirectory(prefix='bmz-editor-') as tmp, helpers['display'](Path(tmp)) as env:
        root = Path(tmp)
        config = root / 'plugins.json'
        config.write_text(json.dumps({'probe': {'path': str(plugin), 'class': 'Probe Synth'}}))
        score = root / 'edit.mz'
        source = '''piece edit
form a:8
tail 0s
track lead = note(A4, 32beats) -> plugin("probe", p7 = 0.5) -> master
'''
        score.write_text(source)
        log = root / 'signal'
        loaded = root / 'loaded'
        env.update(BMZ_PLUGIN_CONFIG=str(config), BMZ_PROBE_FIRST_SAMPLE=str(log), BMZ_PROBE_LOADED=str(loaded))

        def x(*words, check=True):
            return subprocess.run(['xdotool', *words], cwd=root, env=env, capture_output=True, text=True,
                                  check=check, timeout=4).stdout.strip()

        def window(name):
            return x('search', '--onlyvisible', '--name', f'^{name}$', check=False)

        def sample(gain):
            if log.exists():
                for row in log.read_text().splitlines():
                    pid, value, pcm = row.split()
                    if float(value) == gain:
                        return int(pid), float(pcm)

        cmd = [helpers['DESK'], score, '--silent', '--no-daemon', '--patch', '--size', '1080x700']
        with subprocess.Popen(cmd, cwd=root, env=env) as desk:
            try:
                main = until(lambda: window('BMZ Desk'), 'no Desk window')
                x('windowfocus', '--sync', main, 'key', 'l')
                until(loaded.exists, 'Load did not start the isolated editor')
                x('sleep', '.35', 'key', 'e')
                editor_id = until(lambda: window('Probe Synth'), 'native editor did not open')
                x('windowfocus', '--sync', main, 'key', 'space')
                original, before = until(lambda: sample(.5), 'no initial plugin audio')
                players = until(lambda: helpers['players'](desk.pid), 'no paced playback')
                for pos in (75, 225):
                    x('windowraise', editor_id, 'mousemove', '--window', editor_id, str(pos), '10', 'click', '1')
                    pid, after = until(lambda: sample(pos / 300), 'no new performance for the editor gesture')
                    assert pid != original and math.isclose(after / before, pos / 150, rel_tol=1e-5)
                    assert window('Probe Synth') == editor_id and helpers['players'](desk.pid) == players
                assert score.read_text() == source and not list(root.glob('*preset'))
            finally:
                if desk.poll() is None:
                    desk.terminate()
                desk.wait(timeout=5)


def cli(exe, plugin, root, fault='', witness=''):
    env = {'HOME': root, 'PATH': os.defpath, 'XDG_CONFIG_HOME': root, 'XDG_CACHE_HOME': root,
           'LC_ALL': 'C.UTF-8', 'BMZ_PROBE_FAULT': fault, 'BMZ_PROBE_WITNESS': witness}
    cmd = [exe, 'devices', 'inspect', plugin, '--json', '--no-daemon']
    p = subprocess.run(cmd, cwd=root, env=env, capture_output=True, timeout=15)
    if fault:
        assert 0 < p.returncode < 128, (fault, p)
        expected = b'timed out' if fault == 'timeout' else b'crashed'
        assert expected in (p.stderr + p.stdout).lower(), p
    else:
        assert p.returncode == 0 and json.loads(p.stdout)['instrument'], p
    assert b'Probe initialized' not in p.stdout + p.stderr


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('bmz', type=Path)
    parser.add_argument('--x11', action='store_true')
    parser.add_argument('--desk', action='store_true', help='also drive Desk and both editors on a private Xvfb display')
    args = parser.parse_args()
    exe = args.bmz.resolve(strict=True)
    binary = (exe.parent / 'bmz-host').resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix='bmz-host-') as root:
        for suffix in ('clap', 'vst3'):
            plugin = (exe.parent / 'host/fixtures' / f'Probe.{suffix}').resolve(strict=True)
            with worker(binary) as c:
                classes = c.call(SCAN, plugin)
                assert [d['name'] for d in classes] == ['Probe Synth', 'Probe Effect']
                assert all(d['format'] == suffix for d in classes)
            sealed_module(binary, plugin, classes[0]['id'], root)
            instrument(binary, plugin, classes[0]['id'])
            effect(binary, plugin, classes[1]['id'])
            if suffix == 'vst3':
                discrete(binary, plugin, classes[1]['id'])
            live_preview(binary, plugin, classes[1]['id'])
            if args.x11:
                editor(binary, plugin)
            if args.desk:
                desk_editor(exe, plugin)
            cli(exe, plugin, root, 'crash')
            cli(exe, plugin, root)
        with socket.socket(socket.AF_UNIX) as witness:
            path = str(Path(root) / 'helper')
            witness.bind(path)
            witness.listen(1)
            witness.settimeout(1)
            cli(exe, plugin, root, 'timeout', path)
            helper, _ = witness.accept()
            with helper:
                helper.settimeout(1)
                assert helper.recv(1) == b'', 'orphaned plugin helper'
        cli(exe, plugin, root)
    print('host: CLAP + VST3 isolated discovery, events, transport, audio, live preview, state, restart, crash and timeout passed')


if __name__ == '__main__':
    main()
