#!/usr/bin/env python3
"""Drive the real worker protocol without a display, sound card or MIDI port."""
import array
import contextlib
import fcntl
import os
from pathlib import Path
import select
import socket
import struct
import sys
import tempfile
import time

WIRE = 0x424D5A000000000E
COMMAND = struct.Struct('<18Q')
STATUS = struct.Struct('<24Q')
AUDIBLE, SILENT, KEYS_AUDIBLE, PAUSE, KEY, KEY_STREAM, INPUT, CHANGE = 0, 1, 3, 6, 7, 9, 10, 11
SWAP, KEYS_SILENT, SEEK, MORE = 2, 4, 12, 13
PANIC, PLAY_ONCE, SEEK_ONCE, MONITOR_LINK = 8, 14, 15, 16
REPLACE_SEEK, END_FEED = 17, 18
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

    def send(self, generation, value, mode, *options, pcm=None, wire=WIRE):
        data = COMMAND.pack(wire, generation, value, mode, *options, *([0] * (14 - len(options))))
        if pcm is None:
            self.sock.sendall(data)
            return
        fd = os.memfd_create('output-check', os.MFD_ALLOW_SEALING | os.MFD_CLOEXEC)
        try:
            assert os.write(fd, pcm) == len(pcm)
            seals = fcntl.F_SEAL_SHRINK | fcntl.F_SEAL_GROW | fcntl.F_SEAL_WRITE | fcntl.F_SEAL_SEAL
            fcntl.fcntl(fd, fcntl.F_ADD_SEALS, seals)
            rights = [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array.array('i', [fd]))]
            assert self.sock.sendmsg([data], rights) == len(data)
        finally:
            os.close(fd)

    @contextlib.contextmanager
    def pipe(self, generation, mode, value=0):
        producer, consumer = socket.socketpair(socket.AF_UNIX, socket.SOCK_SEQPACKET)
        with producer:
            producer.settimeout(2)
            with consumer:
                data = COMMAND.pack(WIRE, generation, value, mode, *([0] * 14))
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


def check(exe, config):
    for quantum in (480, 512):
        with worker(exe, config) as w:
            start = time.monotonic()
            w.send(1, 11, SILENT, LOOPBACK, quantum, pcm=PCM)
            first = w.until(lambda r: r[13] >= 1)
            r = w.until(lambda r: r[13] >= 12)
            assert time.monotonic() - start > .05, 'unpaced callback'
            assert first[2] == quantum and r[2] == r[6] == r[13] * quantum, r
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
    print('output: paced 480/512, ALSA null, partial shortage, pause, rate, loss/recovery, shared graph gates and protocol passed')
