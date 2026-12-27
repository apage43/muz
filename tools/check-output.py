#!/usr/bin/env python3
"""Drive the real worker protocol without a display, sound card or MIDI port."""
import array
import contextlib
import fcntl
import os
from pathlib import Path
import socket
import struct
import sys
import tempfile
import time

WIRE = 0x424D5A000000000A
COMMAND = struct.Struct('<18Q')
STATUS = struct.Struct('<24Q')
AUDIBLE, SILENT, KEYS_AUDIBLE, PAUSE, KEY, KEY_PCM, INPUT, CHANGE = 0, 1, 3, 6, 7, 9, 10, 11
SWAP, KEYS_SILENT, SEEK, MORE = 2, 4, 12, 13
PLAY_ONCE, SEEK_ONCE = 14, 15
ALSA_NULL, LOOPBACK = 3, 4
PCM = struct.pack('<ff', .5, -.25) * 8192


def peak(r, index):
    return struct.unpack('<f', struct.pack('<I', r[index]))[0]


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
            assert r[6:9] == (24001, 25001, 0) and r[23] == 24001, r
            if quantum == 480:
                assert (peak(r, 9), peak(r, 10)) == (0, .25), r
            held = w.until(lambda h: h[13] >= r[13] + 3)
            assert held[6:11] == (24001, 25001, 0, 0, 0) and not (held[4] or held[14]), held
            w.send(3, 24000, PLAY_ONCE, pcm=head + tail)
            r = w.until(lambda r: r[6] >= 24002)
            assert r[6:9] == (24002, 24001, 0), r
            if quantum == 480:
                assert (peak(r, 9), peak(r, 10)) == (0, .25), r
            w.isolated()

    with worker(exe, config) as w:
        w.send(1, 0, KEYS_SILENT, LOOPBACK, 512)
        w.until(lambda r: r[13] > 0)
        w.send(2, 0, SEEK_ONCE, 50000, pcm=head)
        w.send(2, 24000, MORE, 48000, pcm=head)
        done = w.until(lambda r: r[6] >= 48000)
        assert done[6:9] == (48000, 48000, 0) and not done[4], done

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

    # A replacement can have a shorter auto release. It must not rewind.
    with worker(exe, config) as w:
        w.send(1, 0, KEYS_SILENT, LOOPBACK, 480)
        w.until(lambda r: r[13] > 0)
        w.send(2, 30000, PLAY_ONCE, pcm=head * 2)
        w.until(lambda r: r[1] == 2 and r[6] >= 480)
        w.send(3, 0, SWAP, pcm=head)
        done = w.until(lambda r: r[1] == 3 and r[2] > r[3])
        assert done[7:11] == (24000, 0, 0, 0) and not done[4], done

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
        w.send(2, 0, CHANGE, 0, 0)  # Unplug the loopback device.
        w.until(lambda r: True, error=7)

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
        # Deliver the same pitch to two distinct prepared monitors. Their
        # channel-separated output makes accidental stealing observable.
        for bank, frame in ((0, (.5, 0)), (256, (0, .75))):
            w.send(1, (bank + 60) * 128 + 100, KEY_PCM, 2880, 480, pcm=struct.pack('<ff', *frame) * 3840)
        w.until(lambda r: peak(r, 9) > .17 and peak(r, 10) > .26)
        w.send(1, 0xB04000, INPUT)
        w.until(lambda r: len(w.notes) == 2)
        assert w.notes[-1] == (60, 0)
        # Even a stalled Desk must not strand the MIDI voice after pedal-up.
        w.until(lambda r: peak(r, 9) > .17 and not r[10])
        for packet in (0x904560, 0xB0407F, 0x904500, 0, 0x904F60):
            w.send(1, packet, INPUT)
        w.until(lambda r: r[19] and not r[18])
        assert w.notes == [(60, 100), (60, 0), (69, 96), (69, 0)], w.notes
        w.send(1, 60 * 128, KEY)
        w.until(lambda r: not (r[9] or r[10]))
        w.isolated()

    for version, source, error in ((WIRE - 1, 0, 5), (WIRE, 1, 14)):
        with worker(exe, config) as w:
            w.send(1, 0, SILENT, LOOPBACK, 480, source, pcm=PCM, wire=version)
            w.until(lambda r: True, error=error)


if __name__ == '__main__':
    with tempfile.TemporaryDirectory() as root:
        conf = Path(root, 'alsa.conf')
        conf.write_text('pcm.null { type null }\n')
        check(str(Path(sys.argv[1]).resolve()), conf)
    print('output: paced 480/512, ALSA null, partial shortage, pause, rate, loss/recovery, MIDI ownership and protocol passed')
