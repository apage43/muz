#!/usr/bin/env python3
"""Qualify project supervision against real CLI clients and disposable workers."""

import contextlib
import fcntl
import json
import os
from pathlib import Path
import select
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time

for name in ('BMZ_PROFILE', 'MZ_PROFILE'):
    os.environ.pop(name, None)


BMZ = Path(sys.argv[1]).resolve()
EXAMPLE = Path(__file__).resolve().parents[1] / 'examples' / 'decision'
STAGE = ('stage', '.', '--node', 'reed', '--param', 'gain_db', '--from=-12', '--to=-9',
         '--local', '--summary', 'Check the reply')


def invoke(root, *args, exe=BMZ, error=None):
    p = subprocess.run([exe, *args, '--json'], cwd=root, capture_output=True, timeout=12, text=True)
    assert p.returncode == (4 if error else 0), (args, p.returncode, p.stdout, p.stderr)
    value = json.loads(p.stdout)
    if error:
        assert error in value['error']['message'], (args, value)
    return value


def until(probe):
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline:
        result = probe()
        if result:
            return result
        time.sleep(.02)
    raise AssertionError(f'condition did not become true: {probe}')


def status(root):
    return invoke(root, 'daemon', 'status', '--root', root)


def packet(sock, server, kind, **fields):
    msg = dict(kind=kind, protocol=server['protocol'], build=server['build'], client=0,
               epoch=0, label='', worker=0, force=False, error='', status=None)
    msg.update(fields)
    sock.sendall(json.dumps(msg).encode())
    return json.loads(sock.recv(65536))


def actor(server, name):
    channel = socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET)
    channel.settimeout(2)
    channel.connect('\0' + server['socket'][1:])
    welcome = packet(channel, server, 'hello', label=name)
    assert welcome['kind'] == 'hello' and welcome['client']
    return channel, welcome['client']


def leases(root, server):
    a, editor = actor(server, 'editor')
    b, player = actor(server, 'player')
    with a, b:
        assert editor != player
        edit = packet(a, server, 'acquire', client=editor, label='edit')['epoch']
        transport = packet(b, server, 'acquire', client=player, label='transport')['epoch']
        assert edit and transport and edit != transport
        same = packet(a, server, 'acquire', client=editor, epoch=edit, label='edit')
        assert same['epoch'] == edit
        bad = packet(b, server, 'release', client=editor, epoch=edit, label='edit')
        assert 'foreign_client' in bad['error']
        assert 'stale_lease_epoch' in packet(a, server, 'release', client=editor, epoch=0, label='edit')['error']
        assert 'active_lease' in packet(b, server, 'acquire', client=player, label='edit')['error']
        info = {r['client_id']: r for r in status(root)['activity']}
        assert info[editor]['edit_epoch'] == edit and info[player]['transport_epoch'] == transport
        invoke(root, *STAGE, '--daemon', error='active_lease')
        invoke(root, *STAGE, '--no-daemon', error='daemon.active')
        invoke(root, 'daemon', 'restart', error='daemon.busy')
        a.close()
        until(lambda: all(r['client_id'] != editor for r in status(root)['activity']))
        new = packet(b, server, 'acquire', client=player, label='edit')['epoch']
        assert new and new != edit
        assert 'stale_lease_epoch' in packet(b, server, 'release', client=player, label='edit', epoch=edit)['error']
        assert not packet(b, server, 'release', client=player, label='edit', epoch=new)['error']
        # An unrelated transport owner does not block a genuine edit.
        assert invoke(root, *STAGE, '--daemon')['change']
    until(lambda: not status(root)['clients'])


@contextlib.contextmanager
def blocked(root, *args):
    # Hold only the journal lock, not either lease. The real child blocks in
    # recovery before touching score data, regardless of machine speed.
    fd = os.open(root, os.O_DIRECTORY | os.O_RDONLY)
    fcntl.flock(fd, fcntl.LOCK_EX)
    proc = subprocess.Popen([BMZ, *args, '--json'], cwd=root, stdout=subprocess.PIPE,
                            stderr=subprocess.PIPE, text=True)
    try:
        yield proc
    finally:
        if proc.poll() is None:
            proc.kill()
        proc.wait(timeout=3)
        os.close(fd)


def worker_for(root, proc):
    rows = status(root)['activity']
    return next((a for a in rows if a['pid'] == proc.pid and a['worker_pid']), None)


def confirm_dead(handle):
    assert select.select([handle], [], [], 3)[0], 'orphaned worker'
    os.close(handle)


def jobs(root):
    for action in ('disconnect', 'crash', 'cancel', 'stop'):
        with blocked(root, 'render', '.', '-o', f'{action}.wav', '--daemon') as proc:
            job = until(lambda: worker_for(root, proc))
            handle = os.pidfd_open(job['worker_pid'])
            signal.pidfd_send_signal(handle, signal.SIGSTOP)
            assert job['job'] == 'render' and job['deadline_ms'] > 0
            assert status(root)['jobs'] == 1
            invoke(root, 'daemon', 'stop', error='daemon.busy')
            if action == 'disconnect':
                proc.kill()
            elif action == 'crash':
                signal.pidfd_send_signal(handle, signal.SIGKILL)
            elif action == 'cancel':
                invoke(root, 'daemon', 'cancel', str(job['client_id']))
            else:
                invoke(root, 'daemon', 'stop', '--force')
            confirm_dead(handle)
            out, err = proc.communicate(timeout=4)
            assert proc.returncode != 0 and not (root / f'{action}.wav').exists(), (out, err)
            if action != 'disconnect':
                reason = 'worker.crashed' if action == 'crash' else 'worker.cancelled'
                assert reason in json.loads(out)['error']['message'], (out, err)
        if action != 'stop':
            until(lambda: status(root)['jobs'] == 0)
            assert status(root)['running']
    assert not status(root)['running']


def incompatible(root, initial):
    # Change the embedded build identity of a private executable copy, not a
    # flag in the serving process or an environment override of authentication.
    key = initial['build'].encode()
    original = BMZ.read_bytes()
    assert len(key) == 64 and key in original
    replacement = (b'1' if key[:1] == b'0' else b'0') + key[1:]
    alternate = root.parent / 'other-bmz'
    alternate.write_bytes(original.replace(key, replacement))
    alternate.chmod(0o700)
    assert invoke(root, 'daemon', 'status', exe=alternate)['other_build']
    invoke(root, *STAGE, exe=alternate, error='daemon.incompatible')
    invoke(root, 'check', '.', '--daemon', exe=alternate, error='daemon.incompatible')
    p = subprocess.run([alternate, 'render', '.', '--section', 'refrain#2', '-o', 'local.wav', '--json'],
                       cwd=root, capture_output=True, timeout=15, text=True)
    assert p.returncode == 0 and 'incompatible' in p.stderr and (root / 'local.wav').is_file(), p


def qualification(tmp):
    root = tmp / 'project'
    root.mkdir()
    for src in EXAMPLE.glob('*.mz'):
        shutil.copyfile(src, root / src.name)
    assert not status(root)['running']
    alternate = tmp / 'bmz-supervisor'
    shutil.copy2(BMZ, alternate)
    alternate.chmod(0o700)
    os.environ['BMZ_DAEMON'] = str(alternate)
    os.environ['MZ_DAEMON'] = '/not/a/bmz'
    try:
        started = invoke(root, 'daemon', 'restart')
        assert Path(f"/proc/{started['pid']}/exe").samefile(alternate)
    finally:
        if status(root)['running']:
            invoke(root, 'daemon', 'stop', '--force')
        del os.environ['BMZ_DAEMON']
    # All following launches must ignore the legacy override.
    invoke(root, 'check', '.', '--daemon', error='daemon.absent')
    with blocked(root, *STAGE, '--no-daemon') as proc:
        until(lambda: Path(f'/proc/{proc.pid}/task/{proc.pid}/children').read_text().strip())
        invoke(root, *STAGE, '--no-daemon', error='active_lease')
        invoke(root, 'daemon', 'restart')
        try:
            # Starting a daemon during a standalone edit cannot create a
            # second mutation authority or invalidate the existing lock.
            invoke(root, *STAGE, '--daemon', error='active_lease')
        finally:
            invoke(root, 'daemon', 'stop', '--force')
        proc.kill()
    server = subprocess.Popen([BMZ, 'daemon', 'serve', '--root', root], cwd=tmp)
    try:
        initial = until(lambda: (s if (s := status(root))['running'] else None))
        assert initial['pid'] == server.pid and initial['root'] == str(root.resolve())
        # The supervisor predates both clients. Each supervised worker
        # must honor the requesting process, not the daemon environment.
        for mode in ('stepped', 'smooth'):
            job = subprocess.run([BMZ, 'render', '.', '--frames', '0:6400', '--daemon', '--json',
                                  '-o', f'{mode}.wav'], cwd=root, timeout=12, check=True, capture_output=True,
                                 env=dict(os.environ, BMZ_PATCH_TUNING=mode))
            assert json.loads(job.stdout)['identity']['patch_tuning'] == mode
        invoke(root, 'daemon', 'serve', error='already running')
        for var in ('BMZ_PROFILE', 'MZ_PROFILE'):
            p = subprocess.run([BMZ, 'render', '.', '--daemon', '--json'], cwd=root, capture_output=True,
                               text=True, timeout=4, env=dict(os.environ, **{var: 'offline'}))
            assert p.returncode == 2 and 'E0543' in json.loads(p.stdout)['error']['message'], p
        leases(root, initial)
        incompatible(root, initial)
        restarted = invoke(root, 'daemon', 'restart', root)
        assert restarted['running'] and restarted['pid'] != server.pid
        assert server.wait(timeout=3) == 0
        jobs(root)
        # No stale socket can bypass a still-live lease, or prevent recovery
        # after unclean daemon death. Exercise an unresponsive listener too.
        fresh = invoke(root, 'daemon', 'restart')
        pid = os.pidfd_open(fresh['pid'])
        signal.pidfd_send_signal(pid, signal.SIGSTOP)
        try:
            stalled = status(root)
            assert stalled['running'] and not stalled['responding'] and stalled['pid'] == fresh['pid']
            invoke(root, *STAGE, '--no-daemon', error='daemon.active')
            invoke(root, 'daemon', 'stop', '--force')
            assert select.select([pid], [], [], 3)[0], 'wedged listener survived force'
        finally:
            with contextlib.suppress(ProcessLookupError):
                signal.pidfd_send_signal(pid, signal.SIGKILL)
            os.close(pid)
        recovered = invoke(root, 'daemon', 'restart')
        assert recovered['running'] and not recovered['other_build'] and not recovered['jobs']
    finally:
        subprocess.run([BMZ, 'daemon', 'stop', '--root', root, '--force'], cwd=tmp, timeout=8,
                       stdout=subprocess.DEVNULL)
        if server.poll() is None:
            server.kill()
        server.wait(timeout=3)


with tempfile.TemporaryDirectory(prefix='bmz-relay-') as directory:
    qualification(Path(directory))
print('Daemon passed: leases, stale actors, incompatible builds, worker isolation, cancellation and restart')
