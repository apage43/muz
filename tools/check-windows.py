#!/usr/bin/env python3
"""Exercise the installed Desk/CLI together. Never send events to a user's display."""

import contextlib
import ctypes as ct
import json
import os
from pathlib import Path
import select
import shutil
import signal
import subprocess as sp
import sys
import tempfile
import time

BMZ = Path(sys.argv[1]).resolve(strict=True)
DESK = BMZ.with_name('bmz-desk')
OUTPUT = BMZ.with_name('bmz-output')
EXAMPLE = Path(__file__).resolve().parents[1] / 'examples' / 'decision'
STAGE = ('stage', '.', '--node=reed', '--param=gain_db', '--from=-12',
         '--to=-9', '--local', '--summary=Lift', '--op-id=lost-reply')


def until(check, reason, timeout=10):
    deadline = time.monotonic() + timeout
    while True:
        value = check()
        if value:
            return value
        if time.monotonic() >= deadline:
            raise AssertionError(reason)
        time.sleep(.04)


@contextlib.contextmanager
def display(tmp):
    env = dict(PATH=os.environ['PATH'], LC_ALL='C.UTF-8', BMZ_OUTPUT='null')
    for key in ('HOME', 'XDG_RUNTIME_DIR', 'XDG_CONFIG_HOME', 'XDG_CACHE_HOME', 'XDG_STATE_HOME', 'XDG_DATA_HOME', 'TMPDIR'):
        (tmp / key).mkdir(mode=0o700)
        env[key] = str(tmp / key)
    reader, writer = os.pipe()
    xvfb = sp.Popen(['Xvfb', '-displayfd', str(writer), '-screen', '0', '1360x900x24', '-nolisten', 'tcp', '-noreset'],
                    env=env, pass_fds=[writer])
    os.close(writer)
    try:
        assert select.select([reader], [], [], 5)[0], 'Xvfb startup timed out'
        number = os.read(reader, 64).decode().strip()
        assert number.isdecimal(), 'private X server failed'
        env['DISPLAY'] = ':' + number
        yield env
    finally:
        os.close(reader)
        xvfb.terminate()
        xvfb.wait(timeout=5)


def wait_painted(env, window):
    # X maps the window before the renderer and key handlers are ready.
    # Wait for actual content in the toolbar, not a machine-specific sleep.
    x = ct.CDLL('libX11.so.6')
    x.XOpenDisplay.restype = x.XGetImage.restype = ct.c_void_p
    x.XGetPixel.restype = ct.c_ulong
    con = ct.c_void_p(x.XOpenDisplay(env['DISPLAY'].encode()))
    assert con

    def painted():
        image = ct.c_void_p(x.XGetImage(con, ct.c_ulong(int(window)), 0, 0, 256, 96, ct.c_ulong(-1), 2))
        assert image
        try:
            colors = {x.XGetPixel(image, i, j) for j in range(0, 96, 4) for i in range(0, 256, 4)}
            return len(colors) > 8
        finally:
            x.XDestroyImage(image)

    try:
        until(painted, 'Desk mapped but did not paint')
    finally:
        x.XCloseDisplay(con)


def close_window(env, window):
    # Bare Xvfb has no window manager to receive xdotool's _NET_CLOSE_WINDOW.
    # Deliver its ICCCM request to the client; XDestroyWindow would bypass
    # the unsaved-work prompt and all of Desk's normal shutdown handlers.
    x = ct.CDLL('libX11.so.6')
    x.XOpenDisplay.restype = ct.c_void_p
    x.XInternAtom.restype = ct.c_ulong
    con = ct.c_void_p(x.XOpenDisplay(env['DISPLAY'].encode()))
    assert con
    try:
        class ClientMessage(ct.Structure):
            _fields_ = [('type', ct.c_int), ('serial', ct.c_ulong), ('sent', ct.c_int),
                        ('display', ct.c_void_p), ('window', ct.c_ulong), ('message_type', ct.c_ulong),
                        ('format', ct.c_int), ('data', ct.c_long * 5)]

        event = (ct.c_long * 24)()  # XEvent union
        message = ClientMessage.from_buffer(event)
        message.type = 33  # ClientMessage
        message.display = con
        message.window = int(window)
        message.message_type = x.XInternAtom(con, b'WM_PROTOCOLS', 0)
        message.format = 32
        message.data[0] = x.XInternAtom(con, b'WM_DELETE_WINDOW', 0)
        assert x.XSendEvent(con, ct.c_ulong(message.window), 0, 0, ct.byref(event))
        x.XSync(con, 0)
    finally:
        x.XCloseDisplay(con)


def kill_worker(pid, expected):
    handle = os.pidfd_open(pid)
    try:
        assert os.path.samefile(f'/proc/{pid}/exe', expected), 'unexpected worker'
        signal.pidfd_send_signal(handle, signal.SIGKILL)
        assert select.select([handle], [], [], 4)[0], 'worker survived'
    finally:
        os.close(handle)


def players(pid):
    result = set()
    for children in Path(f'/proc/{pid}/task').glob('*/children'):
        try:
            for child in children.read_text().split():
                if os.path.samefile(f'/proc/{child}/exe', OUTPUT):
                    result.add(int(child))
        except FileNotFoundError:
            continue
    return result


def draft_recovery(root, env, *, hosted):
    # No draft file to reload: the transposition exists only on this roll
    # until *after* loss, explicit recovery and a second successful Play.
    root.mkdir()
    env = env.copy()
    instrument = 'synth.studio()'
    if hosted:
        module = BMZ.parent / 'host/fixtures/Probe.clap'
        config = root / 'plugins.json'
        config.write_text(json.dumps({'probe': {'path': str(module), 'class': 'Probe Synth'}}))
        log = root / 'signal'
        env.update(BMZ_PLUGIN_CONFIG=str(config), BMZ_PROBE_FIRST_SAMPLE=str(log))
        instrument = 'plugin("probe", p7 = 0.5)'
    score = root / 'spine.mz'
    source = f'''piece recover
meter 4/4
tempo 120bpm
form head:1 sustain:32
tail 0s
part melody in head : Poly {{ score {{ | d4:q r:h. | }} }}
track reed = melody -> synth.studio() -> master @ -12dB
track drone = note(A4, 132beats) -> {instrument} -> master @ -18dB
'''
    score.write_text(source)

    def run(*args, check=True):
        return sp.run(args, cwd=root, env=env, capture_output=True, timeout=10, text=True, check=check).stdout

    def sounded():
        if not log.is_file():
            return set()
        return {int(pid) for pid, gain, pcm in map(str.split, log.read_text().splitlines())
                if float(gain) == .5 and float(pcm) != 0}

    def staged():
        return next((root / '.bmz').glob('change-*.json'), None)

    with sp.Popen([DESK, '.', '--size', '1040x680', '--silent', '--no-daemon'], cwd=root, env=env) as desk:
        try:
            win = until(lambda: run('xdotool', 'search', '--onlyvisible', '--name', '^BMZ Desk$',
                                    check=False).strip(), 'no recovery window')
            run('xdotool', 'windowfocus', '--sync', win)
            wait_painted(env, win)
            run('xdotool', 'key', '--delay', '145', '5', 'Tab', 'Up', 'ctrl+1', 'space')
            player, = until(lambda: players(desk.pid), 'no initial output')
            if hosted:
                host, = until(sounded, 'host did not play the fixture')
                kill_worker(host, BMZ.with_name('bmz-host'))
            else:
                kill_worker(player, OUTPUT)
            until(lambda: not players(desk.pid), 'failed graph kept playing')
            assert not staged() and score.read_text() == source
            # A typed plugin fault stops the graph; a lost sink additionally
            # requires Reset. Neither is allowed to auto-resume playback.
            if not hosted:
                run('xdotool', 'key', '--delay', '180', 'ctrl+9', 'ctrl+r')
            assert not players(desk.pid)
            run('xdotool', 'key', 'space')
            assert player not in until(lambda: players(desk.pid), 'explicit Play did not recover')
            if hosted:
                until(lambda: sounded() - {host}, 'replacement host did not make audio')
            run('xdotool', 'key', '--delay', '145', 'space', 'ctrl+5', 'ctrl+Return')
            change = until(staged, 'lost the edited roll').stem.removeprefix('change-')
            after = json.loads(run(BMZ, 'eval', '.', '--change', change, '--json'))
            assert after['performed']['melody']['tones'][0]['pitch_midi'] == 63 and score.read_text() == source
        finally:
            if desk.poll() is None:
                desk.terminate()
            desk.wait(timeout=5)


def rebuilt_bounce(root, env):
    # The library can outlive a rebuild. Replace both paths, not just the
    # CLI, and ensure the first Bounce still uses the pair that opened Desk.
    folder = root / 'moved bin'
    folder.mkdir(parents=True)
    cli, desk = folder / 'bmz', folder / 'bmz-desk'
    shutil.copy2(BMZ, cli)
    shutil.copy2(DESK, desk)
    (folder / 'lib').symlink_to(DESK.parent / 'lib', target_is_directory=True)
    (folder / 'bmz-output').symlink_to(OUTPUT)
    score = root / 'spine.mz'
    score.write_text('piece helper\ntempo 120bpm\nform a:4\ntail 0s\n'
                     'track lead = note(C4, 16beats) -> synth.studio() -> master\n')
    cache = root / 'cache'
    env = dict(env, XDG_CACHE_HOME=str(cache))

    def x(*args):
        return sp.run(['xdotool', *args], env=env, capture_output=True, text=True, timeout=5).stdout.strip()

    with sp.Popen([desk, '.', '--silent', '--no-daemon'], env=env, cwd=root) as process:
        window = None
        try:
            window = until(lambda: x('search', '--onlyvisible', '--name', '^BMZ Desk$'), 'no relocated Desk')
            wait_painted(env, window)
            x('windowfocus', '--sync', window)
            # Neither new name is a usable worker. A fresh lookup or a
            # stripped "(deleted)" path would fail before delivering audio.
            for binary in (cli, desk):
                temp = binary.with_suffix('.new')
                temp.write_bytes(b'')
                temp.replace(binary)
            x('key', '--delay', '145', 'ctrl+8', 'b', 'space')
            until(lambda: players(process.pid), 'Bounce did not play after an atomic rebuild')
            take, = (cache / 'bmz/bounces').glob('*.take')
            with take.open('rb') as data:
                receipt = json.loads(data.read(int.from_bytes(data.read(4), 'little')))
                assert receipt['peak'] > 0 and receipt['frames'] == 8 * 48000
                assert take.stat().st_size == data.tell() + receipt['frames'] * 8
        finally:
            if window and process.poll() is None:
                close_window(env, window)
            elif process.poll() is None:
                process.terminate()
            process.wait(timeout=5)


def qualify(root, env):
    def run(*words, check=True):
        return sp.run(words, cwd=root, env=env, capture_output=True, text=True, timeout=15, check=check)

    def cli(*words, expect=''):
        result = run(BMZ, *words, '--json', check=False)
        assert result.returncode == (4 if expect else 0), (words, result.returncode, result.stdout, result.stderr)
        obj = json.loads(result.stdout)
        if expect:
            assert expect in obj['error']['message'], obj
        return obj

    def status():
        return cli('daemon', 'status')

    def client(pid):
        return next((r for r in status()['activity'] if r['pid'] == pid and r['label'] == 'desk'), None)

    def windows():
        return set(run('xdotool', 'search', '--onlyvisible', '--name', '^BMZ Desk$', check=False).stdout.split())

    def job(process, kind):
        return next((r['worker_pid'] for r in status()['activity'] if r['pid'] == process.pid and r['job'] == kind), 0)

    def keys(window, *words):
        run('xdotool', 'windowraise', window, 'windowfocus', '--sync', window, 'key', '--delay', '145', *words)

    def launch(stack, *options):
        before = windows()
        process = sp.Popen([DESK, '.', '--size', '1040x680', '--silent', *options], cwd=root, env=env)
        stack.callback(close, process)
        window = until(lambda: windows() - before, 'Desk did not open on private X server').pop()
        until(lambda: client(process.pid), 'Desk did not join project')
        wait_painted(env, window)
        return process, window

    def close(process):
        if process.poll() is None:
            process.terminate()
            process.wait(timeout=4)

    before = {p.name: p.read_bytes() for p in root.glob('*.mz')}
    for flags in [('--silent',), ('--check-engine',), ('--check-render', 'unsafe.png')]:
        result = run(DESK, '.', *flags, '--midi-in', check=False)
        assert result.returncode == 2 and not (root / 'unsafe.png').exists(), (flags, result)
    assert not status()['running']
    try:
        with contextlib.ExitStack() as stack:
            a, one = launch(stack)
            b, two = launch(stack, '--daemon')
            assert not any((client(p.pid)['edit_epoch'] or client(p.pid)['transport_epoch']) for p in (a, b))
            keys(one, '3', 'equal', 's', 'Return')
            first = until(lambda: client(a.pid)['edit_epoch'], 'local approval did not claim edit')
            # Moving the stopped playhead is local, even while the other
            # window owns editing. Seeking during playback keeps transport.
            keys(two, 'End', 'Home')
            stopped = client(b.pid)
            assert not stopped['edit_epoch'] and not stopped['transport_epoch'] and not players(b.pid)
            keys(two, 'space')
            until(lambda: players(b.pid), 'second Desk did not play')
            playing = client(b.pid)
            assert playing['transport_epoch'] and not playing['edit_epoch']
            keys(two, 'Home')
            player = until(lambda: players(b.pid), 'Home did not resume playback').pop()
            sought = client(b.pid)
            assert sought['transport_epoch'] == playing['transport_epoch'] and not sought['edit_epoch']
            assert client(a.pid)['edit_epoch'] == first
            keys(one, 'space')
            assert not client(a.pid)['transport_epoch'] and not players(a.pid)
            cli(*STAGE, '--daemon', expect='active_lease')
            cli(*STAGE, '--no-daemon', expect='active_lease')
            cli('daemon', 'restart', expect='daemon.busy')
            note = cli('note', '.', '--add', 'Both desks open', '--op-id=outside', '--daemon')
            assert cli('note', '.', '--daemon') == [note]
            assert first == client(a.pid)['edit_epoch']
            # A worker exit must not trigger a replacement behind the operator's back.
            kill_worker(player, OUTPUT)
            keys(two, '9', 'j', 't')
            assert not players(b.pid)
            keys(two, 'r', 'j', 't')
            assert not players(b.pid), 'reset should leave playback paused'
            keys(two, 'space')
            resumed = until(lambda: players(b.pid), 'explicit Play did not restart output')
            assert player not in resumed
            keys(two, 'shift+t')
            until(lambda: not client(b.pid)['transport_epoch'] and not players(b.pid), 'transport release failed')
            # The listener's journal append must not invalidate the original
            # source closure. Loss, retry, cancellation and promotion are
            # different outcomes; only the last produces a history entry.
            # The window that owns the staged edit must keep it across a
            # dead Lab job. Retry from Lab itself, not by restaging.
            keys(one, '4', 'alt+l')
            lost_lab = until(lambda: job(a, 'compare'), 'Lab did not start a comparison')
            kill_worker(lost_lab, BMZ)
            until(lambda: not job(a, 'compare'), 'dead Lab worker still in status')
            assert not players(a.pid) and client(a.pid)['edit_epoch'] == first
            keys(one, 'alt+l')
            retry_lab = until(lambda: job(a, 'compare'), 'Lab could not retry after worker loss')
            assert retry_lab != lost_lab
            keys(one, 'c')
            until(lambda: not job(a, 'compare'), 'retried Lab survived cancellation')
            assert not players(a.pid)
            keys(one, 'e')
            cache = Path(env['XDG_CACHE_HOME']) / 'bmz' / 'bounces'
            keys(one, 'ctrl+8', 'w')
            child = until(lambda: job(a, 'bounce'), 'bounce did not start in a child')
            kill_worker(child, BMZ)
            until(lambda: not job(a, 'bounce'), 'dead bounce still in status')
            keys(one, 'ctrl+8', 't')
            until(lambda: job(a, 'bounce'), 'explicit retry did not start a new job')
            keys(one, 'x')
            until(lambda: not job(a, 'bounce'), 'cancelled bounce still running')
            assert not list(cache.glob('*.take'))
            keys(one, 'w')
            until(lambda: list(cache.glob('*.take')), 'finished recording not published')
            keys(one, 'l')
            keys(one, '4', 'c')
            until(lambda: job(a, 'compare'), 'comparison did not run in a child')
            keys(one, 'space')
            until(lambda: not job(a, 'compare'), 'comparison survived cancellation')
            assert not players(a.pid)
            keys(one, 'c')
            lost_compare = until(lambda: job(a, 'compare'), 'comparison did not start')
            kill_worker(lost_compare, BMZ)
            until(lambda: not job(a, 'compare'), 'dead comparison still in status')
            assert not players(a.pid) and client(a.pid)['edit_epoch'] == first
            keys(one, 'c')
            until(lambda: players(a.pid), 'match did not deliver staged playback')
            keys(one, 'c', 'a')
            assert {p.name: p.read_bytes() for p in root.glob('*.mz')} == before, 'null output earned an approval'
            # Disconnect must cancel any hidden trial and invalidate old epochs.
            old = status()
            kill_worker(old['pid'], BMZ)
            until(lambda: not players(a.pid), 'playback outlived the supervisor')
            assert not status()['running']
            keys(one, 'ctrl+9', 'shift+r')
            rejoined = until(lambda: client(a.pid), 'operator reconnect failed')
            assert not rejoined['edit_epoch'] and not rejoined['transport_epoch'] and not players(a.pid)
            cli(*STAGE, '--no-daemon', expect='daemon.active')
            prior = status()['pid']
            keys(one, 'shift+d')
            assert status()['pid'] == prior, 'restart bypassed confirmation'
            keys(one, 'shift+d')
            assert status()['pid'] == prior, 'key repeat confirmed a destructive action'
            keys(one, 'shift+y')
            until(lambda: (s := status())['responding'] and s['pid'] != prior and client(a.pid), 'Desk failed to launch sibling supervisor')
            assert not players(a.pid)
            keys(two, 'shift+r')
            until(lambda: client(b.pid), 'second Desk did not reconnect')
            for proc, win in ((a, one), (b, two)):
                close_window(env, win)
                assert proc.wait(timeout=5) == 0
            until(lambda: not status()['clients'], 'client leak')
        # Drop the actual success response; retry may not publish a second change.
        read_end, write_end = os.pipe()
        os.close(read_end)
        try:
            done = sp.run([BMZ, *STAGE, '--daemon', '--json'], env=env, cwd=root, stdout=write_end, timeout=12)
            assert done.returncode == 0
        finally:
            os.close(write_end)
        counter = root / '.bmz/journal/revision'
        revision = counter.read_bytes()
        reply = cli(*STAGE, '--daemon')
        assert reply['change'] and counter.read_bytes() == revision
        changed = tuple('--to=-8' if arg == '--to=-9' else arg for arg in STAGE)
        cli(*changed, '--daemon', expect='different payload')
        assert {p.name: p.read_bytes() for p in root.glob('*.mz')} == before
    finally:
        run(BMZ, 'daemon', 'stop', '--force', check=False)


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='bmz-windows-') as work, display(Path(work)) as environment:
        tree = Path(work) / 'score'
        tree.mkdir()
        for item in EXAMPLE.glob('*.mz'):
            shutil.copyfile(item, tree / item.name)
        qualify(tree, environment)
        rebuilt_bounce(Path(work) / 'replaced', environment)
        draft_recovery(Path(work) / 'sink', environment, hosted=False)
        draft_recovery(Path(work) / 'host', environment, hosted=True)
    print('Windows passed: leases, CLI feedback, interrupted bounce/compare/Lab, live sink and plugin loss with a dirty roll, explicit recovery')
