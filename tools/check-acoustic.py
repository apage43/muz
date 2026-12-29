"""Qualify R8/R9 against a detached executable: python3 tools/check-acoustic.py build/bmz."""

from hashlib import sha256
import json
from math import isclose, isfinite, log10
from pathlib import Path
import re
import runpy
import struct
import sys
import tempfile
import wave


# Reuse the detached binary, private HOME/XDG roots and CLI error checks. The
# writing runner's static-only check() intentionally rejects symbolic numbers.
writing = runpy.run_path(str(Path(__file__).with_name('check-writing.py')))
Cli = writing['Cli']
SOURCE = 'piece.mz'
TELEMETRY = {
    'telemetry.' + name for name in (
        'lufs', 'lra', 'true_peak_dbtp', 'crest_db', 'ltas_2k_4k_db', 'ltas_4k_8k_db',
        'ltas_8k_16k_db', 'mid_side_db', 'sub_150hz_corr',
    )
}
SEVERITY = {'Failed': 'Fail', 'Unverified': 'Warn', 'Warned': 'Warn', 'Passed': 'Pass', 'Measured': 'Info', 'Skipped': 'Info'}


def check(cli, *args, status=0, comparison_error=False):
    p = cli.run('check', SOURCE, '--json', *args, status=status)
    rows = json.loads(p.stdout, parse_constant=writing['reject_constant'])
    assert isinstance(rows, list), (args, rows)
    for row in rows:
        assert row['severity'] == SEVERITY[row['status']], row
        if row['status'] == 'Skipped':
            assert row['value'] is None and row['baseline_delta'] is None and row['analysis'] is None, row
            assert row['detail']['Skipped']['scope'] in ('full', 'section', 'named'), row
            continue
        value, delta = row['value'], row['baseline_delta']
        if type(value) in (int, float):
            assert isfinite(value), row
        else:
            assert value in ('NaN', '-inf', 'inf') and delta is None, row
        if delta is not None:
            assert type(delta) in (int, float) and isfinite(delta), row
            assert '--baseline' in args and not comparison_error, row
        if row['gate_id'] == 'assert' or row['status'] in ('Warned', 'Unverified'):
            assert delta is None, row
    assert any(r['status'] == 'Failed' for r in rows) == (status == 1 and not comparison_error), (args, rows)
    return rows, p.stderr.decode()


def saved_baseline(cli, name, rows, skipped=()):
    saved = json.loads((cli.root / name).read_bytes(), parse_constant=writing['reject_constant'])
    # Only out-of-scope declarations are absent. Every other row, including
    # diagnostics, assertions and non-finite measurements, keeps its wire form.
    assert sorted(r['target'] for r in rows if r['status'] == 'Skipped') == sorted(skipped), rows
    assert saved['metrics'] == [r for r in rows if r['status'] != 'Skipped'], saved
    return saved


def unchanged_audio(cli, name, rows):
    current, stderr = check(cli, '--baseline', name)
    assert 'scope did not match' not in stderr, stderr
    expected = [dict(r, baseline_delta=0) if r['analysis'] and type(r['value']) in (int, float) else r
                for r in rows]
    assert current == expected, (name, current)


def metric(rows, name, target=None):
    found = [r for r in rows if r['gate_id'] == name and r['status'] != 'Skipped' and (target is None or r['target'] == target)]
    assert len(found) == 1, (name, target, rows)
    return found[0]


def window(rows, section, start, frames):
    telemetry = [r for r in rows if r['gate_id'].startswith('telemetry.')]
    assert sorted(r['gate_id'] for r in telemetry) == sorted(TELEMETRY), rows
    assert all(r['target'] == 'master' and r['status'] == 'Measured' for r in telemetry), telemetry
    for r in rows:
        a = r['analysis']
        if r in telemetry or a is not None:
            assert (r['section'], a['sample_rate'], a['start_frame'], a['frames']) == (section, 48000, start, frames), r


SHORT = '''piece probe
meter 2/4
tempo 240bpm
form a:1
tail 0s
part lead : Poly { score { | c4:h | } }
track heard = lead -> synth.studio() -> master @ -12dB
'''


def calibrated(cli):
    # At 48 kHz this 12 kHz sine has samples ++-- at 1/sqrt(2) of the
    # amplitude. A sample-peak meter instead of a 4x one misses by 3 dB.
    fx = '''patch probe_tone() : Fx {
  node tone = osc("sine", 12kHz, phase = 0.125)
  out stereo(tone * 0.25, tone * 0.125)
}
bus master = [probe_tone()]
'''
    cli.write(SOURCE, SHORT + fx)
    rows, _ = check(cli, '--save-baseline', 'probe.json')
    window(rows, None, 0, 24000)
    peak = metric(rows, 'telemetry.true_peak_dbtp')['value']
    assert -12.2 < peak < -11, peak
    assert isclose(metric(rows, 'telemetry.crest_db')['value'], 10 * log10(1.6), abs_tol=0.01)
    assert isclose(metric(rows, 'telemetry.mid_side_db')['value'], 20 * log10(3), abs_tol=0.01)
    assert metric(rows, 'telemetry.ltas_8k_16k_db')['value'] > -0.01
    # BS.1770 K weighting at z^-1 = -i, using the published 48 kHz coefficients.
    shelf = (1.53512485958697 + 2.69169618940638j - 1.19839281085285) / (1 + 1.69065929318241j - 0.73248077421585)
    rlb = 2j / (1 + 1.99004745483398j - 0.99007225036621)
    expected = -0.691 + 10 * log10(abs(shelf * rlb) ** 2 * (0.25**2 + 0.125**2) / 2)
    assert isclose(metric(rows, 'telemetry.lufs')['value'], expected, abs_tol=0.02), rows

    # Change one axis per observation without changing section or piece. An
    # untouched measurement must still compare, even in this mixed report.
    baseline = saved_baseline(cli, 'probe.json', rows)
    edits = {'telemetry.lufs': 'sample_rate', 'telemetry.crest_db': 'start_frame',
             'telemetry.true_peak_dbtp': 'frames'}
    for name, key in edits.items():
        metric(baseline['metrics'], name)['analysis'][key] += 1
    cli.write('windows.json', json.dumps(baseline))
    compared, stderr = check(cli, '--baseline', 'windows.json')
    assert all(metric(compared, name)['baseline_delta'] is None for name in edits), compared
    assert metric(compared, 'telemetry.mid_side_db')['baseline_delta'] == 0
    assert all(stderr.count(key) == 1 for key in edits.values()), stderr

    # Patch registers are f32. An overflowing output is silenced per channel
    # before mixing; the unchanged left channel still sets the true peak.
    cli.write(SOURCE, SHORT + fx.replace('tone * 0.125', 'tone * exp2(90.0) * exp2(90.0)'))
    rows, _ = check(cli, '--audio')
    assert metric(rows, 'telemetry.true_peak_dbtp')['value'] == peak
    assert metric(rows, 'telemetry.mid_side_db')['value'] == 0.0
    assert isclose(metric(rows, 'telemetry.lufs')['value'], expected + 10 * log10(0.8), abs_tol=0.02)

    # Keep the patch output finite (~1.2e38), then overflow f32 in the
    # downstream gain stage. This is a genuine non-finite master render.
    loud = fx.replace('tone * 0.125', 'tone * exp2(64.0) * exp2(63.0)')
    cli.write(SOURCE, SHORT + loud.replace('[probe_tone()]', '[probe_tone(), fx.gain(12dB)]'))
    rows, _ = check(cli, '--audio', status=1)
    assert metric(rows, 'render.non_finite', 'master')['status'] == 'Failed'


MIX = '''piece balance
meter 4/4
tempo 240bpm
form a:1 gap:1 a:1 end:1
tail 0.125s
part low : Poly { score { | c2:w | * 4 } }
part high : Poly { score { | g4:w | * 4 } }
bus bottom = [fx.gain(-6dB)] -> master
track left = low -> synth.studio() -> bottom @ -12dB, pan = -30%
track right = high -> synth.studio() -> master @ -15dB, pan = 85%
check 1 < 2
check left: true_peak(< 0dBTP, scope = any)
check bottom: true_peak(< 0dBTP, scope = full)
check low: true_peak(< 0dBTP, scope = section)
check right: crest(> 0dB, scope = "a")
check high: lufs(< 0LUFS, scope = "a#2")
check master: lufs(< 0LUFS), lra(0LU .. 40LU), crest(> 0dB), ms_ratio(> -100dB)
'''
BANDS = ('ltas(2kHz .. 4kHz, <= 0dB)', 'ltas(4kHz .. 8kHz, <= 0dB)')
CORR = ('sub_mono_corr(75Hz, >= -1)', 'sub_mono_corr(< 800Hz, >= -1)')


def mix(cli, *rules):
    cli.write(SOURCE, MIX + 'check master: ' + ', '.join(rules) + '\n')


def scopes(cli):
    mix(cli, *BANDS, *CORR)
    rows, _ = check(cli)
    assert [r['gate_id'] for r in rows] == ['assert'], rows
    cli.error('check', SOURCE, '--section', 'a#2', '--preview', status=2)
    full, _ = check(cli, '--save-baseline', 'full.json')
    window(full, None, 0, 198000)
    base = saved_baseline(cli, 'full.json', full, ('low', 'right', 'high'))
    assert base['piece'] == 'balance', base
    for key in ('source_sha256', 'engine_sha256'):
        assert re.fullmatch('[0-9a-f]{64}', base[key]), key
    assert {r['target'] for r in full if r['analysis']} == {'master', 'left', 'bottom'}
    skipped = {r['target']: r['detail']['Skipped'] for r in full if r['status'] == 'Skipped'}
    assert skipped == {'low': {'scope': 'section', 'section': None},
                       'right': {'scope': 'named', 'section': 'a'},
                       'high': {'scope': 'named', 'section': 'a#2'}}, skipped
    # Earlier BMZ versions persisted the entire live report, including the
    # three null-valued Skipped rows. These files must still be comparable.
    cli.write('legacy-full.json', json.dumps(dict(base, metrics=full)))
    unchanged_audio(cli, 'legacy-full.json', full)
    text = cli.run('check', SOURCE, '--audio').stdout.decode()
    assert '| SKIPPED | high | lufs (scope = "a#2") | - |' in text, text
    gain = metric(full, 'true_peak', 'bottom')['value'] - metric(full, 'true_peak', 'left')['value']
    assert isclose(gain, -6, abs_tol=0.001), gain
    for rule, reading in [('lufs', 'lufs'), ('lra', 'lra'), ('crest', 'crest_db'), ('ms_ratio', 'mid_side_db'),
                          ('ltas.2000-4000', 'ltas_2k_4k_db'), ('ltas.4000-8000', 'ltas_4k_8k_db')]:
        assert metric(full, rule)['value'] == metric(full, 'telemetry.' + reading)['value'], rule
    corr = {r['analysis']['settings']['SubMono']['cutoff_hz']: r['value'] for r in full if r['gate_id'] == 'sub_mono_corr'}
    assert set(corr) == {75, 800} and abs(corr[75] - corr[800]) > 0.01, corr

    # A repeated setting can carry two limits; only the new cutoff lacks a match.
    mix(cli, CORR[1], 'sub_mono_corr(75Hz, < -1)', CORR[0], 'sub_mono_corr(300Hz, >= -1)', *reversed(BANDS))
    rows, _ = check(cli, '--baseline', 'full.json', status=1)
    pair = []
    for r in rows:
        if not r['analysis']:
            continue
        cutoff = r['analysis']['settings']['SubMono']['cutoff_hz'] if r['gate_id'] == 'sub_mono_corr' else None
        if cutoff == 75:
            pair.append(r['status'])
        assert r['baseline_delta'] == (None if cutoff == 300 else 0), r
    assert sorted(pair) == ['Failed', 'Passed'], rows

    mix(cli, *BANDS, *CORR)
    for occurrence, start, extra in [('a#1', 0, set()), ('a#2', 96000, {'high'})]:
        path = f'section-{start}.json'
        rows, stderr = check(cli, '--section', occurrence, '--baseline', 'full.json', '--save-baseline', path)
        window(rows, occurrence, start, 48000)
        assert {r['target'] for r in rows if r['analysis']} == {'master', 'left', 'low', 'right'} | extra
        omitted = {r['target'] for r in rows if r['status'] == 'Skipped'}
        assert omitted == {'bottom', 'high'} - extra, omitted
        saved_baseline(cli, path, rows, omitted)
        assert metric(rows, 'true_peak', 'left')['value'] == metric(rows, 'true_peak', 'low')['value']
        assert all(r['baseline_delta'] is None for r in rows), rows
        assert stderr.count('frames') == 1 and '198000' in stderr and '48000' in stderr, stderr
        if start:
            assert stderr.count('start_frame') == 1 and str(start) in stderr, stderr


def references(cli):
    rules = '''check lead: stem_null(< -100dB)
check heard: stem_null(< 0dB), true_peak(< 0dBTP)
check master: stem_null(< -100dB, scope = section)
'''
    cli.write(SOURCE, SHORT + rules)
    for args in [('--reference', 'unknown=x.wav'), ('--reference', 'lead'),
                 ('--reference', 'master=x.wav', '--reference', 'master=y.wav')]:
        cli.error('check', SOURCE, *args, status=2)
    cli.error('check', SOURCE, '--reference', 'lead=absent.wav', status=4)
    rows, _ = check(cli, '--reference', 'master=absent.wav')
    for target in ('lead', 'heard'):
        missing = metric(rows, 'stem_null', target)
        assert missing['status'] == 'Unverified' and missing['detail']['Unevaluated'] == 'NoReference', missing
    skipped, = [r for r in rows if r['gate_id'] == 'stem_null' and r['target'] == 'master']
    assert skipped['status'] == 'Skipped' and skipped['detail']['Skipped']['scope'] == 'section', skipped

    cli.run('stems', SOURCE, '--only', 'heard', '--format', 'wav', '-o', 'stems')
    # Both names resolve to the same meter. Give the part its own exported stem
    # and the track a second, asymmetric reference with independently known PCM.
    def reference(name, width, frames=24000, right=0.25):
        with wave.open(str(cli.root / name), 'wb') as wav:
            wav.setparams((2, width, 48000, 0, 'NONE', 'not compressed'))
            sample = int(right * (1 << (width * 8 - 1))).to_bytes(width, 'little')
            wav.writeframes((bytes(width) + sample) * frames)
        return ('--reference', 'lead=stems/heard.wav', '--reference', 'heard=' + name)

    refs = reference('ref.wav', 2)
    original, _ = check(cli, *refs, '--save-baseline', 'stem.json')
    saved_baseline(cli, 'stem.json', original, ('master',))
    assert isclose(metric(original, 'stem_null', 'lead')['value'], -240, abs_tol=1e-7)
    track = metric(original, 'stem_null', 'heard')
    assert -25 < track['value'] < 0, track
    channel = struct.pack('<Q', 24000)
    digest = sha256(channel + bytes(24000 * 4) + channel + struct.pack('<f', 0.25) * 24000).hexdigest()
    assert track['analysis']['settings']['StemNull']['reference_sha256'] == digest, track
    args = ('--baseline', 'stem.json')
    rows, _ = check(cli, *args, *reference('moved=ref.wav', 3))
    assert all(metric(rows, 'stem_null', t)['baseline_delta'] == 0 for t in ('heard', 'lead')), rows
    rows, _ = check(cli, *args, *reference('ref.wav', 2, right=0.125))
    assert metric(rows, 'stem_null', 'heard')['baseline_delta'] is None
    assert metric(rows, 'stem_null', 'lead')['baseline_delta'] == 0
    rows, _ = check(cli, *args, *reference('short.wav', 2, frames=23999), status=1)
    short = metric(rows, 'stem_null', 'heard')
    assert short['status'] == 'Failed' and short['baseline_delta'] is None, short
    assert short['detail']['Unevaluated']['ReferenceLengthMismatch'] == {'reference_frames': 23999, 'rendered_frames': 24000}
    cli.write(SOURCE, SHORT.replace('-12dB', '-6dB') + rules)
    rows, _ = check(cli, *args, *refs, status=1)
    assert metric(rows, 'stem_null', 'lead')['status'] == 'Failed'
    assert isclose(metric(rows, 'true_peak', 'heard')['baseline_delta'], 6, abs_tol=0.001), rows


def diagnoses(cli):
    cli.write(SOURCE, SHORT.replace('c4:h', 'c4:q') + '''track layer = lead -> synth.studio() -> master @ -18dB
check lead: true_peak(< 0dBTP)
check heard: true_peak(< 0dBTP), stem_null(< -90dB)
''')
    rows, _ = check(cli, '--audio', '--save-baseline', 'diagnostics.json', status=1)
    saved_baseline(cli, 'diagnostics.json', rows)
    assert {r['status'] for r in rows} == {'Passed', 'Warned', 'Failed', 'Unverified', 'Measured'}, rows
    failed = metric(rows, 'target.unresolved', 'lead')
    assert failed['status'] == 'Failed' and failed['detail']['Unevaluated'] == 'PartNotOnOneTrack', failed
    loc = failed['location']
    span = loc['span']
    assert Path(loc['file']).name == SOURCE and (cli.root / SOURCE).read_bytes()[span['start']:span['end']] == b'true_peak(< 0dBTP)', loc
    assert metric(rows, 'compile.W0301')['status'] == 'Warned'
    assert metric(rows, 'true_peak', 'heard')['status'] == 'Passed'
    text = cli.run('check', SOURCE, '--audio', status=1).stdout.decode()
    labels = ['| FAIL |', '| UNVERIFIED |', '| WARN |', '| PASS |', '| MEASURED |']
    positions = [text.index(s) for s in labels]
    assert positions == sorted(positions) and '--reference heard=' in text and 'track' in text, text

    cli.write(SOURCE, SHORT)
    rows, _ = check(cli, '--save-baseline', 'plain.json')
    window(rows, None, 0, 24000)
    saved_baseline(cli, 'plain.json', rows)
    unchanged_audio(cli, 'plain.json', rows)

    silent = SHORT.replace('c4:h', 'r:h')
    cli.write(SOURCE, silent)
    rows, _ = check(cli, '--save-baseline', 'quiet.json')
    cli.run('render', SOURCE, '--receipt', '-o', 'silent.wav')
    quiet_print = cli.data('measure', 'silent.wav', '--json')
    silence = metric(quiet_print['metrics'], 'telemetry.lufs')
    assert silence['value'] == '-inf' and silence['detail'] is None, silence
    short = cli.data('measure', 'silent.wav', '--window', 'hit=0:13200', '--json')
    assert metric(short['metrics'], 'telemetry.lufs')['detail']['WindowTooShort']['rms'] == 0
    assert metric(rows, 'telemetry.lufs')['value'] == '-inf'
    assert metric(rows, 'telemetry.mid_side_db')['value'] == 'NaN'
    quiet = saved_baseline(cli, 'quiet.json', rows)
    unchanged_audio(cli, 'quiet.json', rows)
    peak = metric(rows, 'telemetry.true_peak_dbtp')
    assert isclose(peak['value'], -240, abs_tol=1e-7)
    for bad, clue in [(dict(quiet, piece='other'), 'other'), (rows, '--save-baseline'),
                      (dict(quiet, metrics=rows + [dict(peak, value=0)]), 'conflicting')]:
        cli.write('bad.json', json.dumps(bad))
        absolute, stderr = check(cli, '--baseline', 'bad.json', status=1, comparison_error=True)
        assert clue in stderr and absolute == rows, (stderr, absolute)

    cli.write(SOURCE, silent + '''check master: lufs(< 0LUFS), lra(>= 0LU), crest(> 0dB), ms_ratio(> -240dB)
check master: ltas(2kHz .. 4kHz, <= 0dB), sub_mono_corr(150Hz, >= -1), true_peak(<= -240dBTP), true_peak(< -240dBTP)
''')
    rows, _ = check(cli, '--baseline', 'quiet.json', status=1)
    assert metric(rows, 'telemetry.true_peak_dbtp')['baseline_delta'] == 0
    assert sorted(r['status'] for r in rows if r['gate_id'] == 'true_peak') == ['Failed', 'Passed'], rows
    for name in ('lufs', 'lra', 'crest', 'ms_ratio', 'ltas.2000-4000', 'sub_mono_corr'):
        row = metric(rows, name)
        assert row['status'] == 'Failed' and row['value'] in ('NaN', '-inf'), row


def print_windows(cli):
    cli.write(SOURCE, MIX)
    full, _ = check(cli, '--audio')
    second, _ = check(cli, '--section', 'a#2')
    proof = cli.data('render', SOURCE, '--profile', '--receipt', '-o', 'take.wav', '--json')
    assert not proof['reviewable'] and proof['profiled']
    wav, sidecar = (cli.root / name for name in ('take.wav', 'take.wav.receipt.json'))
    original, record = wav.read_bytes(), sidecar.read_bytes()
    args = ('measure', wav)
    for depth in (16, 24):
        name = f'cut-{depth}.wav'
        cli.run('render', SOURCE, '--sample-rate', '44100', '--bit-depth', str(depth),
                '--frames', '100:88200', '--receipt', '-o', name)
        data = cli.data('measure', name, '--section', 'gap', '--json')
        assert data['bit_depth'] == depth and data['sample_rate'] == 44100
        assert data['windows'] == [{'name': 'gap#1', 'start': 44100, 'end': 88200}]
        assert -80 < metric(data['metrics'], 'telemetry.lufs')['value'] < 0
        boundary = cli.data('measure', name, '--window', 'block=100:17740', '--json')
        assert isfinite(metric(boundary['metrics'], 'telemetry.lufs')['value'])
        cli.error('measure', name, '--window', 'early=0:1000', status=4)
        cli.error('measure', name, '--section', 'a#1', status=4)

    # No score, caches or active processor required; even an ineligible print
    # must produce the same readings as a deterministic exact performance.
    (cli.root / SOURCE).unlink()
    whole = cli.data(*args, '--json')
    assert whole['file_sha256'] == proof['file_sha256'] == sha256(original).hexdigest()
    assert whole['receipt_sha256'] == sha256(record).hexdigest()
    window(whole['metrics'], 'print', 0, 198000)
    for r in whole['metrics']:
        assert r['value'] == metric(full, r['gate_id'])['value'], r
    subset = ('--section', 'end', '--section', 'a#2', '--window', 'cross=95999:150001', '--window', 'one=96000:96001')
    measured = cli.data(*args, *subset, '--json')
    for name, start, count in [('end#1', 144000, 54000), ('a#2', 96000, 48000),
                               ('cross', 95999, 54002), ('one', 96000, 1)]:
        rows = [r for r in measured['metrics'] if r['section'] == name]
        window(rows, name, start, count)
        if name == 'a#2':
            for r in rows:
                assert r['value'] == metric(second, r['gate_id'])['value'], r
    excerpt = ('--window', 'answer=96000:109200', '--window', 'block=96000:115200')
    data = cli.data(*args, *excerpt, '--json')
    hit = [r for r in data['metrics'] if r['section'] == 'answer']
    block = [r for r in data['metrics'] if r['section'] == 'block']
    pcm = struct.unpack_from('<26400f', original, 56 + 96000 * 8)
    rms = (sum(x * x for x in pcm) / len(pcm)) ** 0.5
    assert rms > 0 and isfinite(metric(hit, 'telemetry.true_peak_dbtp')['value'])
    for name in ('telemetry.lufs', 'telemetry.lra'):
        row = metric(hit, name)
        info = row['detail']['WindowTooShort']
        assert row['value'] == 'NaN' and info['block_frames'] == 19200
        assert isclose(info['rms'], rms, rel_tol=1e-9)
    assert isfinite(metric(block, 'telemetry.lufs')['value'])
    text = cli.run(*args, *subset, *excerpt).stdout
    assert b'| cross | 95999 | 54002 | telemetry.lufs' in text
    line = next(row for row in text.splitlines() if b'| answer |' in row and b'telemetry.lufs' in row)
    assert b'400 ms' in line and f'RMS {20 * log10(rms):.2f} dBFS'.encode() in line and b'NaN' not in line
    assert sidecar.read_bytes() == record and wav.read_bytes() == original
    for bad in ['0:5', '=0:5', 'bad=-1:4', 'bad=1:1', 'bad=5:2']:
        cli.error(*args, '--window', bad, status=2)
    for bad in [('--section', 'a'), ('--section', 'missing'), ('--window', 'late=1:198001'),
                ('--section', 'a#2', '--window', 'a#2=0:2')]:
        cli.error(*args, *bad, status=4)
    # Audio outside the requested window is still part of the evidence.
    wav.write_bytes(original[:60] + bytes([original[60] ^ 1]) + original[61:])
    cli.error(*args, '--section', 'end', status=4)
    wav.write_bytes(original)
    for field in [dict(bit_depth=24), dict(sample_rate=96000), dict(frames=1), dict(file_sha256='0' * 64)]:
        sidecar.write_text(json.dumps(proof | field))
        cli.error(*args, status=4)
    old = dict(proof)
    del old['sections']
    sidecar.write_text(json.dumps(old))
    assert cli.data(*args, '--json')['metrics'] == whole['metrics']
    cli.error(*args, '--section', 'end', status=4)
    sidecar.write_text('{')
    cli.error(*args, status=4)
    sidecar.unlink()
    cli.error(*args, status=4)


if __name__ == '__main__':
    if not __debug__ or len(sys.argv) != 2:
        raise SystemExit('usage: python3 tools/check-acoustic.py build/bmz (assertions required)')
    with tempfile.TemporaryDirectory(prefix='bmz-acoustic-', dir='/tmp') as directory:
        cli = Cli(Path(sys.argv[1]).resolve(strict=True), Path(directory))
        calibrated(cli)
        scopes(cli)
        references(cli)
        diagnoses(cli)
        print_windows(cli)
        print('Acoustic gates passed: calibrated meters, scopes, statuses, references and baseline diagnostics')
