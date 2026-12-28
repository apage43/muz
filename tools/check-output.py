#!/usr/bin/env python3
"""Drive the real worker protocol without a display, sound card or MIDI port."""
import array
import contextlib
import fcntl
import os
from pathlib import Path
import select
import signal
import socket
import struct
import sys
import tempfile
import time

WIRE = 0x424D5A0000000011
COMMAND = struct.Struct('<18Q')
STATUS = struct.Struct('<25Q')
AUDIBLE, SILENT, KEYS_AUDIBLE, PAUSE, KEY, KEY_STREAM, INPUT, CHANGE = 0, 1, 3, 6, 7, 9, 10, 11
SWAP, KEYS_SILENT, SEEK, MORE = 2, 4, 12, 13
PANIC, PLAY_ONCE, SEEK_ONCE, MONITOR_LINK = 8, 14, 15, 16
REPLACE_SEEK, END_FEED, PRODUCER = 17, 18, 19
FINISHED = 2
ALSA_NULL, LOOPBACK = 3, 4
PCM = struct.pack('<ff', .5, -.25) * 8192
LEFT = struct.pack('<ff', .5, 0) * 480
RIGHT = struct.pack('<ff', 0, .75) * 480


def peak(r, index):
    return struct.unpack('<f', struct.pack('<I', r[index]))[0]


def expect_gate(pipe, expected):
    # The worker half-closes once for key-up and fully closes on cancellation.
    # A latched lift must not mask a later retrigger, steal or panic.
    poll = select.poll()
    poll.register(pipe, 0 if expected < 0 else select.POLLRDHUP | select.POLLIN)
    events = poll.poll(0 if expected == 1 else 2000)
    flags = events[0][1] if events else 0
    if expected < 0:
        assert flags & select.POLLHUP, flags
    elif expected == 2:
        assert flags & select.POLLRDHUP and not (flags & select.POLLHUP), flags
    else:
        assert not flags, flags


def play_period(w, link, pcm):
    link.sendall(pcm)
    assert link.recv(2) == b'\x01'
    if pcm == LEFT:
        r = w.until(lambda r: peak(r, 9) > .17 and not r[10])
    else:
        r = w.until(lambda r: peak(r, 10) > .26 and not r[9])
    assert not any(r[6:9]), r
    return r


class Channel:
    def __init__(self, sock, pid):
        self.sock, self.pid = sock, pid
        self.notes = []

    def send(self, generation, value, mode, *options, pcm=None, inline=b'', refill=None, wire=WIRE):
        words = [wire, generation, value, mode, *options, *([0] * (14 - len(options)))]
        if refill is not None:
            words[7] = refill
        parts = [COMMAND.pack(*words), inline]
        if pcm is None:
            assert self.sock.sendmsg(parts) == COMMAND.size + len(inline)
            return
        fd = os.memfd_create('output-check', os.MFD_ALLOW_SEALING | os.MFD_CLOEXEC)
        try:
            assert os.write(fd, pcm) == len(pcm)
            seals = fcntl.F_SEAL_SHRINK | fcntl.F_SEAL_GROW | fcntl.F_SEAL_WRITE | fcntl.F_SEAL_SEAL
            fcntl.fcntl(fd, fcntl.F_ADD_SEALS, seals)
            rights = [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array.array('i', [fd]))]
            assert self.sock.sendmsg(parts, rights) == COMMAND.size + len(inline)
        finally:
            os.close(fd)

    @contextlib.contextmanager
    def pipe(self, generation, mode, value=0, *, project=0):
        producer, consumer = socket.socketpair(socket.AF_UNIX, socket.SOCK_SEQPACKET)
        with producer:
            producer.settimeout(2)
            with consumer:
                data = COMMAND.pack(WIRE, generation, value, mode, 0, 0, 0, 0, project, *([0] * 9))
                rights = [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array.array('i', [consumer.fileno()]))]
                assert self.sock.sendmsg([data], rights) == len(data)
            yield producer

    def gate(self, generation, slot, velocity=100):
        return self.pipe(generation, KEY_STREAM, slot * 128 + velocity)

    def until(self, condition, *, error=0):
        end = time.monotonic() + 2
        while True:
            r = STATUS.unpack(self.sock.recv(STATUS.size + 1))
            assert r[0] == WIRE and r[5] in (0, error), r
            assert time.monotonic() < end, (r, self.notes)
            if not r[1] and r[22]:
                assert r[23] and not r[1]
                self.notes.append(divmod(r[22] - 1, 128))
                continue
            assert r[21] != 1, 'a nonphysical device must not certify listening'
            if r[5] == error and condition(r):
                return r

    def isolated(self):
        for path in Path(f'/proc/{self.pid}/fd').iterdir():
            try:
                assert not os.readlink(path).startswith('/dev/snd/'), path
            except FileNotFoundError:
                pass  # Transient sealed mappings can have been retired.


@contextlib.contextmanager
def worker(exe, config):
    parent, child = socket.socketpair(socket.AF_UNIX, socket.SOCK_SEQPACKET)
    parent.settimeout(2)
    with child:
        actions = [(os.POSIX_SPAWN_DUP2, child.fileno(), 3)]
        env = dict(os.environ, ALSA_CONFIG_PATH=str(config))
        pid = os.posix_spawn(exe, [exe], env, file_actions=actions)
    try:
        yield Channel(parent, pid)
    finally:
        parent.close()
        try:
            os.kill(pid, 9)
        except ProcessLookupError:
            pass
        os.waitpid(pid, 0)


def check_producer(exe, config):
    # The controller stops supplying PCM. Only the sink clock can pull the
    # continuation (including a one-frame early release) from this point.
    with worker(exe, config) as w:
        w.send(1, 0, KEYS_SILENT)
        w.send(2, 37, SEEK_ONCE, 24000, inline=LEFT * 6, refill=1440)
        with w.pipe(2, PRODUCER, 2880) as link:
            cursor, loaded, recovery = struct.unpack('<QQQ', link.recv(25))
            assert 0 < cursor <= loaded == 2880 and recovery == 0
            producer = Channel(link, w.pid)
            producer.send(2, 2880, MORE, inline=RIGHT * 4, refill=1440)
            producer.send(2, 4800, MORE, 4838, inline=LEFT[:8], refill=1440)
            played = w.until(lambda r: r[6] > 2880)
            assert not played[4] and not peak(played, 9) and peak(played, 10) == .75, played
            done = w.until(lambda r: r[8] == FINISHED)
            assert done[6:8] == (4801, 4838) and not done[4], done
            expect_gate(link, -1)
    for mode in (PAUSE, END_FEED, SEEK_ONCE):
        with worker(exe, config) as w:
            w.send(1, 0, KEYS_SILENT)
            w.send(2, 0, SEEK_ONCE, 24000, inline=LEFT * 4, refill=960)
            with w.pipe(2, PRODUCER, 1920) as link:
                link.recv(25)
                if mode == SEEK_ONCE:
                    w.send(3, 0, SEEK_ONCE, 480, inline=RIGHT, refill=960)
                    r = w.until(lambda r: r[1] == 3 and r[8] == FINISHED)
                    assert peak(r, 10) == .75 and not peak(r, 9), r
                else:
                    w.send(2 if mode == END_FEED else 3, 0, mode)
                expect_gate(link, -1)
    # Let the initial reserve drain. The held sink must explicitly tell
    # even a faster new mix how much PCM is needed to release its clock.
    with worker(exe, config) as w:
        w.send(1, 0, KEYS_SILENT)
        w.send(2, 37, SEEK_ONCE, 24000, inline=LEFT * 4, refill=1920)
        with w.pipe(2, PRODUCER, 1920) as link:
            held = w.until(lambda r: r[22] and not r[8])
            assert held[6:8] == (1920, 1957), held
            for _ in range(6):
                cursor, loaded, recovery = struct.unpack('<QQQ', link.recv(25))
                if recovery:
                    break
            assert (cursor, loaded, recovery) == (1920, 1920, 1920)
            Channel(link, w.pid).send(2, loaded, MORE, refill=1920, inline=RIGHT * 4)
            back = w.until(lambda r: r[8])
            assert back[6:8] == (2400, 2437) and peak(back, 10) == .75, back
    # A producer can neither seek nor write a nonconsecutive block.
    for mode, offset in ((PAUSE, 0), (MORE, 1921)):
        with worker(exe, config) as w:
            w.send(1, 0, KEYS_SILENT)
            w.send(2, 0, SEEK_ONCE, 24000, inline=LEFT * 4, refill=960)
            with w.pipe(2, PRODUCER, 1920) as link:
                Channel(link, w.pid).send(2, offset, mode, inline=RIGHT, refill=960)
                w.until(lambda r: True, error=5)


def check_live(exe, config):
    # Raise the target while held, then lower it enough to resume. The
    # first unheard packet must survive subsequent packets on the same page.
    with worker(exe, config) as w:
        w.send(1, 0, KEYS_SILENT, LOOPBACK, 480)
        w.send(2, 17, SEEK_ONCE, 50017, refill=480, inline=LEFT)
        held = w.until(lambda r: r[22] and not r[8])
        assert held[6:9] == (480, 497, 0) and held[23:] == (480, 0), held
        w.send(2, 480, MORE, refill=1440, inline=RIGHT)
        still = w.until(lambda r: r[13] >= held[13] + 3)
        assert still[6:11] == (480, 497, 0, 0, 0) and still[22] > held[22], still
        w.send(2, 960, MORE, refill=960, inline=LEFT)
        back = w.until(lambda r: r[8])
        assert back[1] == 2 and back[3] == held[3] and back[6:9] == (960, 977, 1), back
        assert (peak(back, 9), peak(back, 10)) == (0, .75), back
        second = w.until(lambda r: r[6] == 1440)
        assert (peak(second, 9), peak(second, 10)) == (.5, 0), second
        w.until(lambda r: not r[8])
        # A one-frame automatic release bypasses even the largest dry target.
        w.send(2, 1440, MORE, 1458, refill=96000, inline=RIGHT[:8])
        done = w.until(lambda r: r[8] == FINISHED)
        assert done[6:8] == (1441, 1458) and done[23] == 1441 and peak(done, 10) == .75, done

    # Replace a retired partial page at the dry cursor. Assemble inline
    # and sealed fragments, then cross a full mapping back to inline PCM.
    with worker(exe, config) as w:
        w.send(1, 0, KEYS_SILENT, LOOPBACK, 480)
        w.send(2, 17, SEEK_ONCE, 48018, refill=480, inline=LEFT)
        w.send(2, 480, END_FEED)
        w.until(lambda r: r[22] and not r[8])
        w.send(3, 17, REPLACE_SEEK, 48018, refill=960, inline=LEFT + RIGHT)
        held = w.until(lambda r: r[1] == 3)
        assert held[2] == held[3] and held[6:9] == (480, 497, 0), held
        w.send(3, 960, MORE, refill=960, pcm=LEFT * 48)
        w.send(3, 24000, MORE, refill=960, pcm=RIGHT * 50)
        w.send(3, 48000, MORE, refill=960, inline=LEFT[:8])
        for n, peaks in ((960, (0, .75)), (1440, (.5, 0)), (24000, (.5, 0)),
                         (24480, (0, .75)), (48000, (0, .75)), (48001, (.5, 0))):
            r = w.until(lambda r: r[6] >= n)
            assert r[1] == 3 and r[2] > r[3] and r[6:8] == (n, n + 17) and r[23] == n, r
            assert (peak(r, 9), peak(r, 10)) == peaks, r
        assert r[8] == FINISHED, r

    # A chased intro and a loop need not meet on a packet boundary. Keep
    # the loop samples in this assembled page after retiring the intro.
    with worker(exe, config) as w:
        w.send(1, 0, KEYS_SILENT, LOOPBACK, 480)
        w.send(2, 479, SEEK, 960, refill=480, inline=LEFT)
        w.send(2, 480, MORE, refill=480, inline=LEFT[:8] + RIGHT * 2)
        r = w.until(lambda r: r[6] >= 1920)
        assert r[7] == 479 and r[23] == 960 and (peak(r, 9), peak(r, 10)) == (0, .75), r

    for generation, at, refill, options, inline, pcm in (
            (1, 480, 480, (), LEFT, None),          # stale generation
            (2, 960, 480, (), LEFT, None),          # out of order
            (2, 480, 0, (), b'', LEFT * 49),        # switches to strict mode
            (2, 480, 481, (), LEFT, None),          # off-grid refill
            (2, 480, 96480, (), LEFT, None),        # excessive refill
            (2, 480, 480, (0, 1), LEFT, None),      # glide on MORE
            (2, 480, 480, (), LEFT[:-8], None),     # incomplete nonfinal period
            (2, 480, 480, (), LEFT[:-4], None),     # unpaired sample
            (2, 480, 480, (), LEFT * 9, None),      # truncated inline packet
            (2, 480, 480, (), LEFT, LEFT),          # ambiguous payload
            (2, 480, 480, (), b'', LEFT * 50)):     # crosses a mapping boundary
        with worker(exe, config) as w:
            w.send(1, 0, KEYS_SILENT, LOOPBACK, 480)
            w.send(2, 0, SEEK_ONCE, 50000, refill=480, inline=LEFT)
            w.send(generation, at, MORE, *options, refill=refill, inline=inline, pcm=pcm)
            w.until(lambda r: True, error=5)


def limiter(delay, release=4):
    return struct.unpack('<4Q', struct.pack('<4d', -6.020599913279624, release, delay, 0))


@contextlib.contextmanager
def paired_start(exe, config, mode, backing, packets, controls):
    # Queue both sources before the first callback: the last-frame case
    # must not depend on how the scheduler interleaves two socket writes.
    with worker(exe, config) as w:
        os.kill(w.pid, signal.SIGSTOP)
        assert os.WIFSTOPPED(os.waitpid(w.pid, os.WUNTRACED)[1])
        w.send(1, 0, KEYS_SILENT, LOOPBACK, 480)
        with w.pipe(1, MONITOR_LINK, project=37) as link:
            # The stopped reader cannot drain this burst until SIGCONT.
            link.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 1 << 20)
            for block in packets:
                link.sendall(block)
            w.send(2, 0, mode, len(backing) // 16, 0, 0, 0, 37, *controls, pcm=backing, refill=480)
            os.kill(w.pid, signal.SIGCONT)
            yield w, link


def check_paired_edges(exe, config):
    silence = bytes(480 * 16)
    left = struct.pack('<4f', .2, 0, .2, 0) * 480
    attack = bytes(479 * 16) + struct.pack('<4f', 0, .4, 0, .4)
    for delay, periods in ((2, 1), (20, 2)):
        packets = [silence, silence, attack] + [silence] * 4
        with paired_start(exe, config, SEEK_ONCE, left * 3, packets, limiter(delay)) as (w, link):
            last = w.until(lambda r: r[8] == FINISHED)
            assert last[6:8] == (1440, 1440) and peak(last, 9) > .19 and not last[10], last
            for period in range(1, 5):
                r = w.until(lambda r: r[13] > last[13])
                assert r[6:10] == (1440, 1440, FINISHED, 0), r
                assert abs(peak(r, 10) - (.14 if period == periods else 0)) < 1e-5, r
                last = r
            for _ in packets:
                assert link.recv(2) == b'\x01'

    # Opposite signs cancel on a common detector. A silent lead-in gives
    # no license to import the gain of a subsequent score-only attack.
    negative = struct.pack('<4f', -.5, 0, -1, 0) * 480
    beat = struct.pack('<4f', .5, 0, .75, 0) * 480
    with paired_start(exe, config, SEEK, silence * 2 + beat * 3, [negative] * 5, limiter(0, 100)) as (w, _):
        for period, expected in enumerate((.35, .35, .4, .4), 1):
            r = w.until(lambda r: r[6] >= 480 * period)
            assert abs(peak(r, 9) - expected) < 1e-5 and not r[10], r

    held = struct.pack('<4f', .4, .2, .4, .2) * 480
    old = struct.pack('<4f', .5, 0, .8, 0) * 480
    new = struct.pack('<4f', .5, 0, .7, 0) * 480
    for delay in (0, 2, 20):
        with paired_start(exe, config, SEEK, old * 20, [held] * 20, limiter(delay)) as (w, _):
            w.until(lambda r: r[6] >= 1920 and peak(r, 10) > .03)
            w.send(3, 0, REPLACE_SEEK, 9600, 1, 0, 0, 37, *limiter(delay), pcm=new * 20, refill=480)
            for period in (1, 2, 3):
                r = w.until(lambda r: r[1] == 3 and r[2] >= r[3] + 480 * period)
                assert (r[21] == 2) == (period <= 2), r
                # Falling input is still subject to the limiter's release.
                assert .43 < peak(r, 9) <= .50001 and peak(r, 10) > .03, r


def check_paired(exe, config):
    # A shared limiter may receive pre-master PCM only from the same
    # installed plan. A stale monitor must use both already processed taps.
    source = struct.pack('<4f', .5, .125, .8, .2) * 480
    monitor = struct.pack('<4f', .4, .2, .4, .2) * 480
    controls = limiter(2)
    for project, left, right in ((37, .5, .5 * .27 / .94), (38, .64, .195)):
        with worker(exe, config) as w:
            w.send(1, 0, KEYS_SILENT, LOOPBACK, 480)
            w.send(2, 0, SEEK, 24000, 0, 0, 0, 37, *controls, inline=source, refill=480)
            w.send(2, 480, MORE, pcm=source * 49, refill=480)
            idle = w.until(lambda r: r[1] == 2 and r[6] >= 960)
            assert (peak(idle, 9), peak(idle, 10)) == (.5, .125), idle
            with w.pipe(2, MONITOR_LINK, project=project) as link:
                for _ in range(10):
                    link.sendall(monitor)
                for _ in range(10):
                    assert link.recv(2) == b'\x01'
                start = w.until(lambda r: peak(r, 10) > .13)
                played = w.until(lambda r: r[13] >= start[13] + 5)
                assert abs(peak(played, 9) - left) < 1e-5 and abs(peak(played, 10) - right) < 1e-5, played
                w.send(2, 0, PANIC)
                expect_gate(link, -1)
                back = w.until(lambda r: r[13] > played[13] and peak(r, 10) == .125)
                assert peak(back, 9) == .5 and back[6] > played[6], back

    for project, args in ((0, controls), (37, (*controls[:2], 0x7ff8000000000000, 0)), (37, (*controls, 1))):
        with worker(exe, config) as w:
            w.send(1, 0, KEYS_SILENT, LOOPBACK, 480)
            w.send(2, 0, SEEK, 24000, 0, 0, 0, project, *args, inline=source, refill=480)
            w.until(lambda r: True, error=5)


def check(exe, config):
    check_live(exe, config)
    check_paired(exe, config)
    check_paired_edges(exe, config)
    check_producer(exe, config)
    for quantum in (480, 512):
        with worker(exe, config) as w:
            start = time.monotonic()
            w.send(1, 11, SILENT, LOOPBACK, quantum, pcm=PCM)
            first = w.until(lambda r: r[13] >= 1)
            r = w.until(lambda r: r[13] >= 12)
            assert time.monotonic() - start > .05, 'unpaced callback'
            assert first[2] == quantum and r[2] == r[6] == r[13] * quantum, r
            assert first[24] == (-quantum) % 480 and r[24] == (-r[2]) % 480, r
            assert r[7] == (11 + r[2]) % 8192 and r[11:13] == (48000, quantum), r
            assert not (r[4] or r[14] or any(r[17:21])) and 0 < r[15] <= r[16], r
            assert (peak(r, 9), peak(r, 10)) == (.5, .25), r
            w.isolated()

    # An initial chased suffix is distinct from replay at the same cursor.
    # Check logical time, PCM address and signal across both page boundaries.
    with worker(exe, config) as w:
        frames, offset = 48000, 40800
        intro = frames - offset
        first = struct.pack('<ff', .5, 0) * intro
        full = struct.pack('<ff', 0, .25) * frames
        audio = first + full
        w.send(1, 0, KEYS_SILENT, LOOPBACK, 480)
        w.until(lambda r: r[13] > 0)
        w.send(2, offset, SEEK, frames, pcm=audio[:24000*8])
        for pos in (24000, 48000):
            w.send(2, pos, MORE, pcm=audio[pos*8:(pos+24000)*8])
        for n in (1920, 9600, 25440, 49440, 57120):
            r = w.until(lambda r: r[1] == 2 and r[6] >= n)
            assert r[7] == (offset + r[6]) % frames, r
            assert r[23] == (r[6] if r[6] < intro else intro + r[7]), r
            assert (peak(r, 9), peak(r, 10)) == ((.5, 0) if n < intro else (0, .25)), r
        w.isolated()

    # Only the last frame is on the right. A wrap into either the first
    # page or the start of a materialized take would leak left-channel PCM.
    for quantum in (480, 512):
        with worker(exe, config) as w:
            w.send(1, 0, KEYS_SILENT, LOOPBACK, quantum)
            w.until(lambda r: r[13] > 0)
            head = struct.pack('<ff', .5, 0) * 24000
            tail = struct.pack('<ff', 0, .25)
            # A release can finish earlier than its upper bound.
            w.send(2, 1000, SEEK_ONCE, 80000, pcm=head)
            w.send(2, 24000, MORE, 25001, pcm=tail)
            r = w.until(lambda r: r[6] >= 24001)
            assert r[6:9] == (24001, 25001, FINISHED) and r[23] == 24001, r
            if quantum == 480:
                assert (peak(r, 9), peak(r, 10)) == (0, .25), r
            held = w.until(lambda h: h[13] >= r[13] + 3)
            assert held[6:11] == (24001, 25001, FINISHED, 0, 0) and not (held[4] or held[14]), held
            w.send(3, 24000, PLAY_ONCE, pcm=head + tail)
            r = w.until(lambda r: r[6] >= 24002)
            assert r[6:9] == (24002, 24001, FINISHED), r
            if quantum == 480:
                assert (peak(r, 9), peak(r, 10)) == (0, .25), r
            w.isolated()

    with worker(exe, config) as w:
        w.send(1, 0, KEYS_SILENT, LOOPBACK, 512)
        w.until(lambda r: r[13] > 0)
        w.send(2, 0, SEEK_ONCE, 50000, pcm=head)
        w.send(2, 24000, MORE, 48000, pcm=head)
        done = w.until(lambda r: r[6] >= 48000)
        assert done[6:9] == (48000, 48000, FINISHED) and not done[4], done

    # Make a real producer run dry. Three pages cannot yet unfreeze the
    # playhead; page four resumes on the first unheard frame, not wall time.
    with worker(exe, config) as w:
        w.send(1, 0, KEYS_SILENT, LOOPBACK, 480)
        w.until(lambda r: r[13] > 0)
        w.send(2, 17, SEEK_ONCE, 144017, pcm=head)
        held = w.until(lambda r: r[22] and not r[8])
        assert held[6:9] == (24000, 24017, 0) and held[4] == held[22] and not held[14], held
        for pos in (24000, 48000, 72000):
            w.send(2, pos, MORE, pcm=struct.pack('<ff', 0, .25) * 24000)
        still = w.until(lambda r: r[13] >= held[13] + 5)
        assert still[6:11] == (24000, 24017, 0, 0, 0) and still[22] > held[22], still
        w.send(2, 96000, MORE, pcm=head)
        back = w.until(lambda r: r[8])
        assert back[6:9] == (24480, 24497, 1) and back[4] == back[22], back
        assert (peak(back, 9), peak(back, 10)) == (0, .25)

    # Retire a partial producer, keep its remaining audio, then replace
    # it at the held cursor rather than at the earlier cue in the packet.
    with worker(exe, config) as w:
        w.send(1, 0, KEYS_SILENT, LOOPBACK, 480)
        w.until(lambda r: r[13] > 0)
        w.send(2, 17, SEEK_ONCE, 144017, pcm=head)
        w.send(2, 24000, END_FEED)
        held = w.until(lambda r: r[22] and not r[8])
        assert held[1] == 2 and held[6:9] == (24000, 24017, 0), held
        w.send(3, 17, REPLACE_SEEK, 144017, pcm=head)
        w.send(3, 24000, MORE, pcm=struct.pack('<ff', 0, .25) * 24000)
        # The new generation must not break a dry hold for a single page.
        still = w.until(lambda r: r[1] == 3 and r[13] >= held[13] + 5)
        assert still[6:11] == (24000, 24017, 0, 0, 0) and still[22] > held[22], still
        for pos in (48000, 72000, 96000):
            w.send(3, pos, MORE, pcm=head)
        back = w.until(lambda r: r[1] == 3 and r[8])
        assert back[6:9] == (24480, 24497, 1) and back[23] == 24480, back
        assert (peak(back, 9), peak(back, 10)) == (0, .25)

    # A replacement can have a shorter auto release. It must not rewind.
    with worker(exe, config) as w:
        w.send(1, 0, KEYS_SILENT, LOOPBACK, 480)
        w.until(lambda r: r[13] > 0)
        w.send(2, 30000, PLAY_ONCE, pcm=head * 2)
        w.until(lambda r: r[1] == 2 and r[6] >= 480)
        w.send(3, 0, SWAP, pcm=head)
        done = w.until(lambda r: r[1] == 3 and r[2] > r[3])
        assert done[7:11] == (24000, FINISHED, 0, 0) and not done[4], done

    # The literal null PCM is defined in a private ALSA configuration; do not
    # consult the user's default output or let an alias resolve to hardware.
    with worker(exe, config) as w:
        w.send(1, 0, AUDIBLE, ALSA_NULL, pcm=PCM)
        r = w.until(lambda r: r[13] >= 4)
        assert r[2] == r[6] == r[12] * r[13] and not r[14], r
        w.isolated()

    with worker(exe, config) as w:
        w.send(1, 0, AUDIBLE, LOOPBACK, 480, 1, pcm=PCM)
        w.until(lambda r: r[6] > 0 and r[18])
        w.send(1, 48000, CHANGE, 480, 240)
        r = w.until(lambda r: r[14] > 0)
        assert r[4] == 240 and r[14] == 1 and r[2] == 480 * r[13] - 240, r
        w.send(2, 0, PAUSE)
        pause = w.until(lambda r: r[1] == 2 and not r[8])
        w.send(2, 48000, CHANGE, 480, 240)
        r = w.until(lambda r: r[13] >= pause[13] + 5)
        assert r[4] == 240 and r[14] == 1 and r[6:8] == pause[6:8], r
        w.send(2, 44100, CHANGE, 512, 8192)
        changed = w.until(lambda r: r[11:13] == (44100, 512))
        r = w.until(lambda r: r[13] >= changed[13] + 4)
        delta = r[2] - changed[2]
        assert abs(delta - (r[13] - changed[13]) * 512 * 48000 / 44100) < 1, r
        with w.gate(2, 41) as held, w.pipe(2, MONITOR_LINK) as mix:
            w.send(2, 0, CHANGE, 0, 0)  # Unplug the loopback device.
            w.until(lambda r: True, error=7)
            expect_gate(held, -1)
            expect_gate(mix, -1)

    with worker(exe, config) as w:
        # Explicit recovery: seek from the last confirmed cursor, no attacks.
        w.send(1, pause[7], AUDIBLE, LOOPBACK, 480, pcm=PCM)
        r = w.until(lambda r: r[6] > 0)
        assert r[7] == (pause[7] + r[6]) % 8192 and not w.notes and not r[14], r

    with worker(exe, config) as w:
        w.send(1, 0, KEYS_AUDIBLE, LOOPBACK, 480, 1)
        w.until(lambda r: r[18] and r[13] >= 1)
        for packet in (0x903C64, 0xB0407F, 0x803C00, 0xE00050, 0xB00A05):
            w.send(1, packet, INPUT)
        w.until(lambda r: r[20] == 2)
        assert w.notes == [(60, 100)], w.notes
        idle_fds = len(list(Path(f'/proc/{w.pid}/fd').iterdir()))
        # Three owners of one pitch share a graph. None sends periodic PCM.
        with (w.gate(1, 60) as keys, w.gate(1, 128 + 60) as preview,
              w.gate(1, 256 + 60) as midi, w.pipe(1, MONITOR_LINK) as mix):
            played = play_period(w, mix, LEFT)
            gap = w.until(lambda r: r[13] >= played[13] + 3)
            assert not any(gap[6:11]), gap  # No replay or song progress.
            for pipe in (keys, preview, midi, mix):
                expect_gate(pipe, 1)
            w.send(1, 60 * 128, KEY)
            expect_gate(keys, 2)
            play_period(w, mix, RIGHT)
            expect_gate(keys, 2)
            expect_gate(midi, 1)
            expect_gate(preview, 1)
            with w.gate(1, 60) as again:
                expect_gate(keys, -1)
                play_period(w, mix, LEFT)
                # The pedal acts in the worker, without another Desk lift.
                w.send(1, 0xB04000, INPUT)
                expect_gate(midi, 2)
                w.until(lambda r: len(w.notes) == 2)
                assert w.notes[-1] == (60, 0)
                expect_gate(again, 1)
                expect_gate(preview, 1)
                w.send(1, (128 + 60) * 128, KEY)
                expect_gate(preview, 2)
                play_period(w, mix, RIGHT)
                with contextlib.ExitStack() as bank:
                    others = [bank.enter_context(w.gate(1, i)) for i in range(16)]
                    expect_gate(again, -1)  # Oldest held Keys strike stolen.
                    expect_gate(midi, 2)
                    expect_gate(preview, 2)
                    play_period(w, mix, LEFT)
                    w.send(1, 3 * 128, KEY)
                    expect_gate(others[3], 2)
                    with w.gate(1, 42) as newest:
                        expect_gate(others[3], -1)  # Steal tails before held keys.
                        expect_gate(others[0], 1)
                        expect_gate(newest, 1)
                        play_period(w, mix, RIGHT)
            # A MIDI lift can precede the delayed graph attack. Preserve a tap.
            with w.gate(1, 256 + 60) as tap:
                expect_gate(midi, -1)
                expect_gate(tap, 2)
                play_period(w, mix, LEFT)
                expect_gate(tap, 2)
            for packet in (0x904560, 0xB0407F, 0x904500):
                w.send(1, packet, INPUT)
            with w.gate(1, 256 + 69) as sustained:
                play_period(w, mix, RIGHT)
                expect_gate(sustained, 1)
                for packet in (0, 0x904F60):
                    w.send(1, packet, INPUT)
                expect_gate(sustained, 2)
                w.until(lambda r: r[19] and not r[18])
                assert w.notes == [(60, 100), (60, 0), (69, 96), (69, 0)], w.notes
                play_period(w, mix, LEFT)
            # Publish the last release block and close before reading credit.
            mix.sendall(RIGHT)
        final = w.until(lambda r: peak(r, 10) > .26)
        quiet = w.until(lambda r: r[13] >= final[13] + 3)
        assert not any(quiet[6:11]), quiet
        assert len(list(Path(f'/proc/{w.pid}/fd').iterdir())) == idle_fds
        w.isolated()

    with worker(exe, config) as w, contextlib.ExitStack() as stack:
        w.send(1, 0, KEYS_AUDIBLE, LOOPBACK, 480)
        w.until(lambda r: r[13] > 0)
        held = stack.enter_context(w.gate(1, 48))
        links = [stack.enter_context(w.pipe(1, MONITOR_LINK)) for _ in range(49)]
        expect_gate(links[0], -1)
        play_period(w, links[1], LEFT)
        play_period(w, links[-1], RIGHT)
        for link in links[1:]:
            expect_gate(link, 1)
        expect_gate(held, 1)
        w.send(1, 0, PANIC)
        with w.gate(1, 48) as next_key, w.pipe(1, MONITOR_LINK) as next_mix:
            expect_gate(held, -1)
            for link in links[1:]:
                expect_gate(link, -1)
            play_period(w, next_mix, LEFT)
            expect_gate(next_key, 1)
            # A shortage during idle periods is not a missed live note.
            w.until(lambda r: not any(r[9:11]))
            w.send(1, 48000, CHANGE, 480, 240)
            next_mix.sendall(bytes(480 * 8))
            assert next_mix.recv(2) == b'\x01'
            gap = w.until(lambda r: r[2] % 480 == 240)
            assert not any(gap[6:11]) and not gap[4] and not gap[14], gap

    for version, source, error in ((WIRE - 1, 0, 5), (WIRE, 1, 14)):
        with worker(exe, config) as w:
            w.send(1, 0, SILENT, LOOPBACK, 480, source, pcm=PCM, wire=version)
            w.until(lambda r: True, error=error)


if __name__ == '__main__':
    with tempfile.TemporaryDirectory() as root:
        conf = Path(root, 'alsa.conf')
        conf.write_text('pcm.null { type null }\n')
        check(str(Path(sys.argv[1]).resolve()), conf)
    print('output: paced 480/512, ALSA null, live packets, refill, pause, rate, loss/recovery, shared graph gates and protocol passed')
