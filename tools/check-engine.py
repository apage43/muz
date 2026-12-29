#!/usr/bin/env python3
"""Qualify the live graph and clocked null device: tools/check-engine.py build/bmz."""

from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
import json
from math import isclose
import os
from pathlib import Path
import runpy
import select
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import time


BMZ = Path(sys.argv[1]).resolve(strict=True)
SCORE = '''piece paced
meter 1/4
tempo 240bpm
form lead:1 answer:1
tail 0.031s
part line = stack([note(C4, 0.5beats).shift(0.5beats), note(E4, 1beats).shift(1beats)])
track lead_voice = line -> synth.studio(waveform = "sine") -> group @ -6dB
bus group = [fx.gain(-3dB)] -> master
bus master = [fx.limiter(lookahead_ms = 3ms, ceiling_db = -6dB)]
'''
FRAMES = 24_000 + 1_488  # Including the explicit tail; neither packet nor callback aligned.

# The wash rings for 1.5s on its strip, but none reaches the master.
SILENT_RETURN = '''piece silent_return
meter 1/4
tempo 120bpm
form song:1
patch resonance() : Instrument {
  node ring = env.adsr(1ms, 5ms, 100%, 1500ms)
  out stereo(osc.sine(note.freq) * ring * 0.20)
}
patch null_return() : Fx { out stereo(audio.in_l * 0, audio.in_r * 0) }
track dry = note(C5, 0.18beats) -> synth.studio() -> master
track wash = note(C3, 0.8beats) -> resonance() -> muted
bus muted = [null_return()] -> master
'''

# A dense late entrance with held voices and real processor latency. The
# fresh graph at the loop head starts inside a page; neither the first
# traversal nor the combined stream ends on one.
SEEK_SCORE = '''piece paged
tempo 120bpm
form stretch:6
part line = stack([note(C4, 24beats), note(E4, 5beats).shift(9beats), note(G4, 4beats).shift(10beats), note(A4, 1beats).shift(11beats), note(B4, 2beats).shift(12beats), note(D5, 1beats).shift(13beats)])
track lead = line -> synth.studio(waveform = "sine") -> group @ -12dB
bus group = [fx.gain(-3dB)] -> master
bus master = [fx.limiter(lookahead_ms = 3ms, ceiling_db = -6dB)]
'''

# No prefix replay to sample this upcoming load. One light opening note,
# then a held eight-voice chord on a four-times oversampled instrument.
SEEK_RISE = '''piece rise
tempo 120bpm
form stretch:2
patch banked() : Instrument {
  oversample(4)
  node bank = map([1, 2, 3], fn(k) => osc.sine(note.freq * k))
  out stereo(sum(bank) * 0.025 * env.adsr(2ms, 10ms, 100%, 12ms))
}
track opening = note(C4, 1beats) -> synth.studio() -> master @ -12dB
track held = stack([note(C3, 4beats), note(E3, 4beats), note(G3, 4beats), note(B3, 4beats), note(D4, 4beats), note(F4, 4beats), note(A4, 4beats), note(C5, 4beats)]).shift(3beats) -> banked() -> master
'''


def environment(root):
    env = {'PATH': os.defpath, 'LC_ALL': 'C.UTF-8', 'BMZ_OUTPUT': 'null'}
    for name in ('HOME', 'XDG_CACHE_HOME', 'XDG_DATA_HOME', 'XDG_STATE_HOME',
                 'XDG_CONFIG_HOME', 'XDG_RUNTIME_DIR'):
        folder = root / name
        folder.mkdir(mode=0o700)
        env[name] = str(folder)
    return env


def family(pid):
    """Only inspect processes spawned by this qualification."""
    proc = Path('/proc') / str(pid)
    yield proc
    for task in (proc / 'task').glob('*'):
        try:
            children = (task / 'children').read_text().split()
        except (FileNotFoundError, ProcessLookupError):
            continue
        for child in children:
            yield from family(child)


def inspect_devices(pid, outputs):
    for proc in family(pid):
        try:
            if (proc / 'exe').readlink().name == 'bmz-output':
                outputs.add(proc.name)
            for fd in (proc / 'fd').glob('*'):
                try:
                    target = os.readlink(fd)
                except (FileNotFoundError, ProcessLookupError):
                    continue
                assert not target.startswith(('/dev/snd/', '/dev/dri/')), (proc, target)
        except (FileNotFoundError, ProcessLookupError):
            continue


def check(root, env, mode, period, *, interrupt=False):
    command = [BMZ, 'desk', '.', '--check-engine', '--json', '--period', str(period)]
    outputs = set()
    started = time.monotonic()
    with subprocess.Popen(command, cwd=root, env={**env, 'BMZ_PROFILE': mode},
                          stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                          stderr=subprocess.PIPE, text=True) as process:
        try:
            while True:
                inspect_devices(process.pid, outputs)
                if interrupt and outputs:
                    # Only terminate our own loopback child, retaining a stable
                    # process identity even if its numeric PID is recycled.
                    worker = next(iter(outputs))
                    fd = os.pidfd_open(int(worker))
                    try:
                        child = Path('/proc', worker)
                        if child not in family(process.pid) or (child / 'exe').readlink().name != 'bmz-output':
                            raise AssertionError('loopback worker changed during interruption test')
                        signal.pidfd_send_signal(fd, signal.SIGKILL)
                    finally:
                        os.close(fd)
                    stdout, stderr = process.communicate(timeout=3)
                    assert process.returncode == 4, (process.returncode, stdout, stderr)
                    assert 'worker' in (stdout + stderr).lower() or 'bmz-output' in (stdout + stderr)
                    return
                try:
                    stdout, stderr = process.communicate(timeout=0.02)
                    break
                except subprocess.TimeoutExpired:
                    if time.monotonic() - started > 10:
                        raise
        finally:
            if process.poll() is None:
                process.kill()
    assert process.returncode == 0, (command, process.returncode, stdout, stderr)
    if mode in ('seek', 'play'):
        assert len(outputs) == 1, (f'expected one paced {mode} worker', outputs)
    else:
        assert len(outputs) >= 2, ('no observed restart of the paced worker', outputs)
    r = json.loads(stdout)
    assert (r['profile'], r['rate'], r['period'], r['block']) == (mode or 'check', 48000, period, 256), r
    if mode in ('play', 'seek'):
        q = r['seek']
        assert q['chase_frames'] == 0 and q['emitted_frames'] >= r['frames'], r
        assert q['rendered_frames'] == q['emitted_frames'] + q['latency_frames'], r
        if mode == 'seek' or q['finished']:
            assert q['emitted_frames'] == r['frames'], r
        assert r['missing_frames'] == r['sink_underruns'] == q['starved_frames'] == 0, r
        assert r['reference_blake3'] == r['pcm_blake3'] and len(r['pcm_blake3']) == 64, r
        if mode == 'play':
            if q['cue']:
                assert q['reference'] == 'live_seek' and r['seeks'] == 1, r
            return r
    if mode == 'seek':
        if env.get('BMZ_SEEK_HEAD'):
            assert q['start'] == q['cue'] == 0 and q['end'] == r['frames'] == 144000, r
            assert q['pages'] == 6 and q['intro_blocks'] == q['repeat_setup_ns'] == 0, r
            assert r['loop_wraps'] >= 2, r
        else:
            assert q['start'] == 9 * 24000 and q['end'] - q['start'] == 144000, r
            assert q['end'] - q['cue'] == 84001 and r['frames'] == 228001, r
            assert q['pages'] == 10 and q['intro_blocks'] > 0 and q['repeat_setup_ns'] > 0, r
            assert q['latency_frames'] > 0 and r['loop_wraps'] >= 3, r
        assert q['first_signal_frame'] < r['block'], r
        assert 0 < q['setup_ns'] <= q['first_page_ns'] <= q['prepared_ns'] <= r['warm_ns'], r
        assert q['startup_ns'] > 0 and r['warm_ns'] <= q['first_consumed_ns'] <= q['first_signal_ns'], r
        assert 0 < q['required_pages'] <= q['ready_pages'] < q['pages'], r
        assert (q['ready_pages'] - 1) * 24000 < q['lead_frames'] <= q['prepared_frames'] < r['frames'], r
        assert q['prepared_frames'] <= q['ready_pages'] * 24000, r
        assert q['pumps'] > 3 and 0 < q['streamed_blocks'] <= q['loop_blocks'] + q['intro_blocks'], r
        assert q['loop_blocks'] > 0 and q['loop_blocks'] + q['intro_blocks'] == r['blocks'], r
        assert r['blocks'] >= (q['rendered_frames'] + 255) // 256, r
        assert 0 < r['p50_ns'] <= r['p95_ns'] <= r['p99_ns'] <= r['max_ns'], r
        assert r['max_ns'] == r['slow_blocks'][0]['ns'], r
        assert 24000 < q['stress_frames'] < q['lead_frames'] < r['frames'], r
        assert q['cancelled'] and q['stopped'] and r['warm_ns'] > 0, r
        assert r['seeks'] == 3 and r['paused_periods'] >= 9, r
        assert q['replay_ns'] > 0 and q['head_rebuild_ns'] > 0 and q['reused_frames'] == q['end'] - q['start'], r
        assert r['periods'] * period >= r['paced_frames'] > r['frames'] + q['reused_frames'], r
        assert r['master_peak'] > 0 and r['sink_peak'] > 0, r
        print(f"seek {period}: pages={q['pages']} ready={q['ready_pages']} required={q['required_pages']} "
              f"lead={q['lead_frames']} stress={q['stress_frames']} wraps={r['loop_wraps']} "
              f"head_rebuild={q['head_rebuild_ns']}ns replay={q['replay_ns']}ns reused={q['reused_frames']} "
              f"chase={q['chase_frames']} latency={q['latency_frames']} "
              f"first_page={q['first_page_ns']}ns signal={q['first_signal_ns']}ns blocks={r['blocks']} "
              f"p99={r['p99_ns']}ns max={r['max_ns']}ns misses={r['missing_frames']}")
        return r['pcm_blake3']
    assert r['frames'] == FRAMES if mode else 8192 <= r['frames'] < FRAMES, r
    assert r['master_peak'] > 0 and r['strip_peak'] > 0 and r['noodle_peak'] > 0 and r['sink_peak'] > 0, r
    assert r['seeks'] >= 2 and r['loop_wraps'] >= 4 and r['mix_changes'] >= 2 and r['paused_periods'] >= 6, r
    assert 0 < r['recovery_ns'] <= 2_000_000_000, r
    assert r['periods'] * period >= r['paced_frames'] and r['peak_ns'] >= r['cpu_ns'] > 0, r
    assert r['missing_frames'] == r['sink_underruns'] == r['replayed_frames'] == 0, r
    if mode == 'offline':
        assert r['paced_frames'] == r['pad_frames'] == 0, r
    else:
        assert r['paced_frames'] == r['frames'] + r['pad_frames'] and r['pad_frames'] < 480, r
        assert r['paced_frames'] % 480 == 0, r
    assert 0 < r['p50_ns'] <= r['p95_ns'] <= r['p99_ns'] <= r['max_ns'], r
    assert r['blocks'] >= (r['frames'] + 255) // 256 and len(r['slow_blocks']) == min(40, r['blocks']), r
    assert r['slow_blocks'][0]['ns'] == r['max_ns'], r
    assert len([n for n in r['nodes'] if n['frames'] >= r['frames'] and n['ns'] > 0]) >= 3, r
    if mode == 'audition':
        assert r['warm_ns'] > 0 and r['reference_blake3'] == r['pcm_blake3'], r
    else:
        assert not r['reference_blake3'], r
    print(f"{r['profile']} {period}: frames={r['frames']} periods={r['periods']} "
          f"p99={r['p99_ns']}ns max={r['max_ns']}ns misses={r['missing_frames']}")
    return r['pcm_blake3']


def play(root, env, period, *, end, cue=0, tail=0, silence=0):
    if cue:
        env = {**env, 'BMZ_SEEK_AT': str(cue)}
    r = check(root, env, 'play', period)
    q = r['seek']
    assert q['outcome'] == 'live' and q['render_ratio'] > 0 and q['bounce_seconds'] == 0, r
    assert q['replay_ns'] > 0 and q['reused_frames'] >= min(72_000, end + tail - cue), r
    if q['render_ratio'] < 0.5:
        assert 0 < q['lead_frames'] < 4800, r
    assert (q['start'], q['cue'], q['end']) == (0, cue, end), r
    assert r['seeks'] == int(cue != 0) and q['reference'] == ('live_seek' if cue else 'offline'), r
    remaining = end + tail - cue
    assert r['frames'] == min(3 * 48_000, remaining), r
    assert q['stopped'] and q['finished'] is (remaining <= 3 * 48_000), r
    assert r['frames'] <= r['paced_frames'] <= r['periods'] * period, r
    if q['finished']:
        assert r['paced_frames'] == r['frames'], r
    assert r['loop_wraps'] == r['replayed_frames'] == 0, r
    assert r['master_peak'] > 0 and r['sink_peak'] > 0, r
    # Receipts may coalesce, so distinguish silence by PCM position, not wall time.
    assert 0 < r['warm_ns'] <= q['first_consumed_ns'] <= q['first_signal_ns'], r
    assert silence <= q['first_signal_frame'] < silence + r['block'], r
    print(f"play {period}: cue={cue} frames={r['frames']} consumed={r['paced_frames']} "
          f"chase={q['chase_frames']} latency={q['latency_frames']} "
          f"finished={q['finished']} first={q['first_consumed_ns']}ns "
          f"replay={q['replay_ns']}ns reused={q['reused_frames']} "
          f"signal={q['first_signal_ns']}ns at={q['first_signal_frame']}")
    return r['pcm_blake3']


def held_attack(root, env):
    # The first key is already down at the late cue; the second attacks
    # exactly there. Compare the whole attack, hold and releases against
    # a separate score played from zero, not another seek into the same DSP.
    def passage(beats):
        (root / 'spine.mz').write_text(f'''piece entrance
meter 1/4
tempo 120bpm
form song:{beats + 1}
tail 0s
patch swelling() : Instrument {{
  node amp = env.adsr(40ms, 5ms, 80%, 50ms)
  out stereo(osc.sine(note.freq) * amp * 0.20)
}}
part line = stack([note(A4, {beats + .5}beats, gate = 1), note(E5, 0.25beats, gate = 1).shift({beats}beats)])
track lead = line -> swelling() -> master
automate lead.gain_db = curve([[{max(0, beats - 1)}beats, -6dB]], "step")
''')
        return play(root, env, 512, cue=beats * 24_000, end=(beats + 1) * 24_000)

    assert passage(9) == passage(0), 'held key, simultaneous attack or chased fader differed from fresh attacks'


def long_cues(root, env):
    # Exercise the full selection, not a short replacement range. The only
    # note enters 62.5 ms after the cue and sounds through the last bar.
    for seconds in (300, 301):
        end = seconds * 48_000
        for tail in (0, 1488):
            (root / 'spine.mz').write_text(f'''piece finish
meter 1/4
tempo 120bpm
form ending:{seconds * 2}
tail {tail / 48_000}s
track lead = note(C4, 0.375beats, gate = 1).shift({2 * seconds - .375}beats) -> synth.studio() -> master
''')
            play(root, env, 512, cue=end - 12_000, end=end, tail=tail, silence=3_000)


def plugin_latency(root, env):
    # Keep a dry voice sounding through both changes. The parallel rack
    # starts later, exposing a misplaced branch, duplicated attack or lost
    # frame even when the same mistake affects both playback passes.
    (root / 'spine.mz').write_text('''piece shifting
meter 1/4
tempo 240bpm
form verse:1
tail 0s
track bed = note(C4, 1beats) -> synth.studio() -> master @ -12dB
track echo = note(E4, 0.5beats).shift(0.5beats) -> synth.studio() -> rack([[rack([[plugin("aux")], [fx.gain()]])]], mix = 75%) -> master @ -12dB
''')
    for fmt in ('clap', 'vst3'):
        module = (BMZ.parent / 'host/fixtures' / f'Probe.{fmt}').resolve(strict=True)
        (root / 'plugins.json').write_text(json.dumps({'aux': {'path': str(module), 'class': 'Probe Effect'}}))
        reference = check(root, env, 'play', 480)
        assert reference['master_peak'] > 0 and reference['seek']['latency_frames'] == 0
        if fmt == 'vst3':
            # A broken editor factory cannot take down an audio-only worker.
            audio = check(root, dict(env, BMZ_PROBE_FAULT='view'), 'play', 480)
            assert audio['pcm_blake3'] == reference['pcm_blake3'] and audio['sink_peak'] > 0
        for fault, latency in [('settle', 5), ('live-change', 39)]:
            r = check(root, dict(env, BMZ_PROBE_FAULT=fault), 'play', 480)
            q = r['seek']
            assert q['reference'] == 'live' and q['finished'] and q['latency_frames'] == latency, r
            assert q['reused_frames'] == 12_000 and q['replay_ns'] > 0, r
            assert r['frames'] == r['paced_frames'] == 12000 and q['rendered_frames'] == 12000 + latency, r
            assert r['pcm_blake3'] == reference['pcm_blake3'], (fmt, fault, r)


def concurrent_seek(root, env, crash):
    # Hold every worker in its first setup callback. A serial opener
    # cannot pass this barrier, regardless of how fast the machine is.
    path = root / ('failed.sock' if crash else 'ready.sock')
    env = dict(env, BLOOD_THREADS='4', BMZ_PROBE_RENDEZVOUS=str(path), BMZ_PROBE_STARTUP='1')
    with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as gate, \
            ThreadPoolExecutor(1) as pool, ExitStack() as stack:
        gate.bind(str(path))
        gate.listen(3)
        gate.settimeout(5)
        if crash:
            job = pool.submit(subprocess.run, [BMZ, 'desk', '.', '--check-engine', '--json', '--period', '480'],
                              cwd=root, env=dict(env, BMZ_PROFILE='play'), stdin=subprocess.DEVNULL,
                              capture_output=True, timeout=10)
        else:
            job = pool.submit(check, root, env, 'play', 480)
        workers = []
        # Successful playback is independently rendered by a new graph.
        for _ in range(1 if crash else 2):
            group = {}
            for _ in range(3):
                conn = stack.enter_context(gate.accept()[0])
                conn.settimeout(2)
                tag = conn.recv(2)
                pid, _, _ = struct.unpack('3i', conn.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
                fd = os.pidfd_open(pid)
                stack.callback(os.close, fd)
                workers.append(fd)
                group[tag] = conn, fd
            assert set(group) == {b'Cs', b'Ve', b'Ce'}, group
            if crash:
                # Fail the last insert first. The instrument must win the
                # diagnostic and the healthy nested VST3 must still close.
                for tag in (b'Ce', b'Cs'):
                    conn, fd = group.pop(tag)
                    conn.sendall(b'x')
                    assert select.select([fd], [], [], 1)[0]
            for conn, _ in group.values():
                conn.sendall(b'r')
        result = job.result()
        assert len(select.select(workers, [], [], 0)[0]) == len(workers), 'host leaked after concurrent setup'
        if crash:
            reason = (result.stdout + result.stderr).lower()
            assert 0 < result.returncode < 128 and b'lead.instrument' in reason and b'crash' in reason, reason
        return result


def hosted_events(directory, cue):
    # Observe what each isolated synth actually applied, including the new
    # graph for the unpaged comparison. Effects may log parameter events too.
    read_events = runpy.run_path(str(Path(__file__).with_name('check-midi-events.py')))['read_events']
    synths = 0
    for trace in directory.glob('*.events'):
        events = read_events(trace, 256)
        notes = [e for e in events if e.kind in ('on', 'off')]
        if not notes:
            continue
        synths += 1
        assert events[0].frame == cue, events[:5]
        assert [(e.frame, e.kind, e.key) for e in notes] == [(cue, 'on', 69), (264000, 'off', 69)], notes
        assert notes[0].note == notes[1].note and notes[0].value > 0, notes
        assert [(e.frame, e.detail, e.key, e.value) for e in events if e.kind == 'midi'] == [
            (cue, 176, 1, 64)], events[:5]
        assert [(e.frame, e.value) for e in events if e.kind == 'param' and e.detail == 8] == [
            (cue, 1), (240000, 0)], events[:5]
        volume = next(e for e in events if e.kind == 'expression' and e.detail == 0)
        assert volume.frame == cue and volume.note == notes[0].note, volume
        assert isclose(volume.value, .25 + .75 * cue / 264000, abs_tol=1e-7), volume
    assert synths == 2, 'expected held-note events in both playback and its independent reference'


def hosted_seek(root, env):
    # Off-grid cue in a sustained voice. Preparation may overlap inside
    # this one strip; processing must still follow its serial/rack order.
    modules = BMZ.parent / 'host/fixtures'
    aliases = {name: {'path': str((modules / f'Probe.{kind}').resolve(strict=True)), 'class': 'Probe ' + role}
               for name, kind, role in [('voice', 'clap', 'Synth'), ('branch', 'vst3', 'Effect'), ('last', 'clap', 'Effect')]}
    (root / 'plugins.json').write_text(json.dumps(aliases))
    (root / 'spine.mz').write_text('''piece chased
meter 4/4
tempo 120bpm
form line:3
tail 0s
part melody = stack(note(A4, 11beats, gate = 1.0).express({ volume: [[0, 0.25], [1, 1.0]] }), cc_event(1, 50%, 2beats))
track lead = melody -> clap("voice", p8 = 0) -> [rack([[vst3("branch", params = {Gain: 0.25})], [fx.gain(-6dB)]]), clap("last", params = {Gain: 0.5})] -> master
automate lead.instrument.p8 = curve([[1beats, 1], [10beats, 0]], "step")
''')
    env = dict(env, BMZ_SEEK_AT='216001', BMZ_PROBE_FAULT='settle')
    traces = root / 'hosted-events'
    traces.mkdir()
    first = check(root, dict(env, BLOOD_THREADS='1', BMZ_PROBE_EVENTS=str(traces)), 'play', 480)
    hosted_events(traces, 216001)
    second = concurrent_seek(root, env, False)
    concurrent_seek(root, env, True)
    for r in (first, second):
        q = r['seek']
        assert q['cue'] == 216001 and q['latency_frames'] > 0 and q['finished'], r
        assert q['first_signal_frame'] < r['block'] and r['sink_peak'] > 0, r
    assert first['pcm_blake3'] == second['pcm_blake3']
    assert first['seek']['latency_frames'] == second['seek']['latency_frames']

    # The hosted return needs the source and a separate detector. The
    # unconnected native branch can start later, but its own bus must
    # follow it. Serial playback keeps the original earliest-start plan.
    (root / 'spine.mz').write_text('''piece sibling
meter 4/4
tempo 120bpm
form line:3
tail 0s
track source = note(A4, 12beats) -> synth.studio() -> group
track key = note(E4, 1beats).shift(9beats) -> synth.studio() -> master
track lead = note(C4, 12beats) -> clap("voice") -> master
track dry = note(G4, 1beats).shift(10beats) -> synth.studio() -> native
bus group = [plugin("branch", sidechain = "key", params = {Gain: 0.5})] -> final_bus
bus final_bus = [fx.gain(-3dB)] -> master
bus native = [fx.gain(-6dB)] -> master
''')
    serial = check(root, dict(env, BLOOD_THREADS='1'), 'play', 480)
    packed = check(root, dict(env, BLOOD_THREADS='4'), 'play', 480)
    for r in (serial, packed):
        assert r['seek']['cue'] == 216001 and r['seek']['latency_frames'] > 0, r
        assert r['sink_peak'] > 0, r
    assert serial['pcm_blake3'] == packed['pcm_blake3']


def main(root):
    env = environment(root)
    source = root / 'spine.mz'
    source.write_text(SCORE)
    # The public CLI must reject hardware input before bootstrapping a GPU,
    # a physical sink, or even an otherwise valid offline profile.
    for flags in (['--silent', '--midi-in'], ['--check-engine', '--midi-in', '20:0'],
                  ['--check-render', 'no.png', '--midi-in'], ['--check-engine', '--period', '481']):
        result = subprocess.run([BMZ, 'desk', '.', *flags], env=env, cwd=root,
                                stdin=subprocess.DEVNULL, capture_output=True, timeout=4)
        assert result.returncode == 2, (flags, result.returncode, result.stdout, result.stderr)
    assert not (root / 'no.png').exists()
    check(root, env, 'full', 480, interrupt=True)
    check(root, env, '', 512)
    offline = check(root, env, 'offline', 480)
    assert check(root, env, 'full', 480) == offline
    assert check(root, env, 'audition', 512) == offline
    assert play(root, env, 512, end=24_000, tail=1_488, silence=6_000) == offline
    # The tail is audible playback time but not a valid position in the form.
    result = subprocess.run([BMZ, 'desk', '.', '--check-engine', '--json', '--period', '480'],
                            env={**env, 'BMZ_PROFILE': 'play', 'BMZ_SEEK_AT': '24000'}, cwd=root,
                            stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=4)
    assert result.returncode == 2 and 'BMZ_SEEK_AT' in result.stdout + result.stderr, result
    assert source.read_text() == SCORE
    # Silence inside the form never spends the half-second release hold.
    # The final frame still lands exactly on a page boundary.
    source.write_text(SCORE.replace('answer:1', 'answer:7').replace('tail 0.031s\n', ''))
    play(root, env, 480, end=96_000, tail=24_000, silence=6_000)
    source.write_text(SILENT_RETURN)
    play(root, env, 512, end=24_000, tail=24_000)
    source.write_text(SEEK_SCORE)
    check(root, env, 'seek', 512, interrupt=True)
    seek = check(root, env, 'seek', 480)
    assert check(root, {**env, 'BMZ_SEEK_AT': str(9 * 24000)}, 'seek', 512) == seek
    head = play(root, env, 480, end=24 * 24_000)
    assert play(root, env, 512, end=24 * 24_000, cue=9 * 24_000 + 1) != head
    assert source.read_text() == SEEK_SCORE
    source.write_text(SEEK_RISE)
    check(root, {**env, 'BMZ_SEEK_AT': '0', 'BMZ_SEEK_HEAD': '1'}, 'seek', 512)
    assert source.read_text() == SEEK_RISE
    held_attack(root, env)
    long_cues(root, env)
    assert not list(root.rglob('*.receipt.json')) and not list(root.rglob('*.wav'))
    plugin_latency(root, env)
    hosted_seek(root, env)


if __name__ == '__main__':
    with tempfile.TemporaryDirectory(prefix='bmz-engine-') as tmp:
        main(Path(tmp))
