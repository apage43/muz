#!/usr/bin/env python3
"""Capture Linux Pianoteq 9.2.4 presets as project-owned VST3 component state.

  pianoteq_state.py --fxp MyPreset.fxp --plugin piano -o piano.state
  pianoteq_state.py --preset 'Exact factory name' --plugin piano -o piano.state
  pianoteq_state.py --inspect piano.state

Capturing runs the installed plugin via bmz devices state. Factory capture
also runs the matching standalone on loopback. Only use trusted installations.
Inspection is offline and accepts raw components and BMZ's MZV3 captures.
"""

import argparse
from contextlib import contextmanager
import http.client
import json
import os
from pathlib import Path
import re
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import time
from xml.sax.saxutils import escape

MAX_STATE = 64 << 20
PREFS = 'Pianoteq92.prefs'
VERSION = 0x00090204
BANK = 'bmz-capture'


def read_state(path: Path) -> bytes:
    with path.open('rb') as f:
        data = f.read(MAX_STATE + 1)
    if len(data) > MAX_STATE:
        raise ValueError('state exceeds 64 MiB')
    return data


def component_state(data: bytes) -> bytes:
    if not data.startswith(b'MZV3'):
        return data
    if len(data) < 8:
        raise ValueError('truncated MZV3 header')
    end = 8 + struct.unpack_from('<I', data, 4)[0]
    if end > len(data):
        raise ValueError('truncated MZV3 component')
    return data[8:end]


def component_preset(state: bytes) -> bytes:
    """Validate the outer component, bank and selected program before slicing."""
    if not 208 <= len(state) <= MAX_STATE:
        raise ValueError('invalid component size')
    for at, magic in ((0, b'VstW'), (16, b'CcnK'), (24, b'FBCh'), (32, b'Pt9q'),
                      (176, bytes.fromhex('a09813fe02000000')), (204, b'PrVK')):
        if not state.startswith(magic, at):
            raise ValueError(f'invalid Pianoteq component at byte {at}')
    if struct.unpack_from('>I', state, 36)[0] != VERSION:
        raise ValueError('expected Linux Pianoteq 9.2.4 state')
    n = struct.unpack_from('<I', state, 200)[0]
    if not 4 <= n <= len(state) - 204:
        raise ValueError('invalid program length')
    if (struct.unpack_from('>I', state, 20)[0] != len(state) - 24 or
            struct.unpack_from('>I', state, 172)[0] != len(state) - 176 or
            struct.unpack_from('<I', state, 188)[0] != n + 12):
        raise ValueError('inconsistent component lengths')
    return state[204:204 + n]


def with_program(state: bytes, payload: bytes) -> bytes:
    old = component_preset(state)
    if not payload.startswith(b'PrVK') or len(state) + len(payload) - len(old) > MAX_STATE:
        raise ValueError('invalid or oversized replacement program')
    result = bytearray(state[:204])
    result.extend(payload)
    result.extend(memoryview(state)[204 + len(old):])
    struct.pack_into('>I', result, 20, len(result) - 24)
    struct.pack_into('>I', result, 172, len(result) - 176)
    struct.pack_into('<I', result, 188, len(payload) + 12)
    struct.pack_into('<I', result, 200, len(payload))
    return bytes(result)


def fxp_program(fxp: bytes) -> tuple[bytes, str]:
    if not 64 <= len(fxp) <= MAX_STATE or fxp[:4] != b'CcnK' or fxp[8:12] != b'FPCh' or fxp[16:20] != b'Pt9q':
        raise ValueError('expected a Pianoteq 9 opaque .fxp program')
    if struct.unpack_from('>I', fxp, 4)[0] not in (0, len(fxp) - 8):
        raise ValueError('invalid .fxp length')
    if struct.unpack_from('>I', fxp, 56)[0] != len(fxp) - 60 or fxp[60:64] != b'PrVK':
        raise ValueError('invalid .fxp program chunk')
    return fxp[60:], fxp[28:56].split(b'\0', 1)[0].decode('utf-8', 'replace')


def identity(name: str) -> bytes:
    encoded = name.encode('utf-8')
    return struct.pack('<I', len(encoded)) + encoded


def require_program(payload: bytes, name: str) -> None:
    if identity('LEAN-PRESET') in payload:
        raise ValueError('LEAN-PRESET references can restore only a base sound; save a full .fxp program')
    if not name.strip() or identity(name) not in payload:
        raise ValueError('program does not retain the exact preset name')


def config_root(env) -> Path:
    xdg = Path(env.get('XDG_CONFIG_HOME', ''))
    if xdg.is_absolute():
        return xdg
    home = Path(env.get('HOME', ''))
    if not home.is_absolute():
        raise ValueError('set an absolute HOME or XDG_CONFIG_HOME for configuration lookup')
    return home / '.config'


def config_paths(env):
    override = env.get('BMZ_PLUGIN_CONFIG') or env.get('MZ_PLUGIN_CONFIG')
    if override:
        yield Path(override)
        return
    if any(Path(env.get(name, '')).is_absolute() for name in ('XDG_CONFIG_HOME', 'HOME')):
        base = config_root(env)
        for app in ('bmz', 'mz'):
            yield base / app / 'plugins.json'
    yield Path('plugins.json')


def resolve_plugin(value: str, class_id: str | None, env):
    """Match devices' alias search, preserving config-relative path and class."""
    path = Path(value).expanduser()
    config = None
    if '/' not in value or path.suffix.lower() not in ('.clap', '.vst3'):
        for candidate in config_paths(env):
            try:
                with candidate.open('rb') as f:
                    data = f.read((8 << 20) + 1)
            except FileNotFoundError:
                continue
            if len(data) > 8 << 20:
                raise ValueError('plugin registry exceeds 8 MiB')
            aliases = json.loads(data)
            if not isinstance(aliases, dict):
                raise ValueError('expected a plugin alias object')
            if value not in aliases:
                continue
            entry = aliases[value]
            if not isinstance(entry, dict) or not isinstance(entry.get('path'), str) or not entry['path']:
                raise ValueError('plugin alias requires a path')
            path = candidate.parent / entry['path']
            fmt = entry.get('format') or path.suffix[1:]
            if not isinstance(fmt, str) or fmt.lower() != 'vst3':
                raise ValueError('Pianoteq capture requires a VST3 alias')
            if class_id is None:
                class_id = next((entry[k] for k in ('plugin_id', 'class', 'class_id') if k in entry), '')
                if not isinstance(class_id, str):
                    raise ValueError('expected a VST3 class string')
            config = candidate.resolve()
            break
    if config is None and path.suffix.lower() != '.vst3':
        raise ValueError('unknown plugin alias; check plugins.json or BMZ_PLUGIN_CONFIG')
    if not (path.is_file() or path.is_dir()):
        raise ValueError('missing VST3 file or bundle')
    return path.absolute(), class_id, config


def private_user_root(prefs: Path, root: Path) -> None:
    text = prefs.read_text(encoding='utf-8')
    folder = escape(str(root) + '/', {'"': '&quot;'})
    tag = f'<VALUE name="user_root_folder" val="{folder}"/>'
    text, count = re.subn(r'<VALUE name="user_root_folder" val="[^"]*"\s*/>', lambda _: tag, text)
    if not count:
        if '</PROPERTIES>' not in text or 'user_root_folder' in text:
            raise ValueError('unrecognized Pianoteq preferences layout')
        text = text.replace('</PROPERTIES>', tag + '\n</PROPERTIES>', 1)
    prefs.write_text(text, encoding='utf-8')


@contextmanager
def isolated_environment(output: Path, prefs: Path, plugin: Path):
    output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix='.bmz-piano-', dir=output.parent) as tmp:
        work = Path(tmp)
        env = os.environ.copy()
        for key in ('XDG_CONFIG_HOME', 'XDG_CACHE_HOME', 'XDG_DATA_HOME', 'XDG_STATE_HOME', 'XDG_RUNTIME_DIR'):
            (work / key).mkdir(mode=0o700)
            env[key] = str(work / key)
        copied = work / 'XDG_CONFIG_HOME/Modartt' / PREFS
        copied.parent.mkdir()
        shutil.copyfile(prefs, copied)
        copied.chmod(0o600)
        (work / 'user').mkdir()
        private_user_root(copied, work / 'user')
        # Never apply a user's default state or alias parameters to the base.
        # A path with an explicit format may not itself have a .vst3 suffix.
        config = work / 'plugins.json'
        config.write_text(json.dumps({'capture': {'path': str(plugin), 'format': 'vst3'}}))
        env['BMZ_PLUGIN_CONFIG'] = str(config)
        yield work, copied, env


def rpc(port: int, method: str, params):
    body = json.dumps({'jsonrpc': '2.0', 'id': 1, 'method': method, 'params': params}).encode()
    conn = http.client.HTTPConnection('127.0.0.1', port, timeout=60)
    try:
        conn.request('POST', '/jsonrpc', body, {'Content-Type': 'application/json'})
        response = conn.getresponse()
        if response.status != 200:
            raise ValueError(f'Pianoteq {method}: HTTP {response.status}')
        reply = json.loads(response.read())
        if not isinstance(reply, dict) or 'error' in reply or 'result' not in reply:
            raise ValueError(f'Pianoteq {method} failed; check preset name and license')
        return reply['result']
    finally:
        conn.close()


def factory_program(standalone: Path, name: str, work: Path, prefs: Path, env) -> Path:
    command = [standalone, '--headless', '--prefs', prefs]
    version = subprocess.run([*command, '--version'], env=env, check=True, capture_output=True, timeout=30)
    if not re.search(rb'\bPianoteq version 9\.2\.4(?:[\s/]|$)', version.stdout):
        raise ValueError('expected Linux Pianoteq 9.2.4 standalone')
    with socket.socket() as sock:
        sock.bind(('127.0.0.1', 0))
        port = sock.getsockname()[1]
    server = subprocess.Popen([*command, '--serve', f'127.0.0.1:{port}'], env=env,
                              stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    ready = False
    try:
        deadline = time.monotonic() + 120
        while True:
            try:
                info = rpc(port, 'getInfo', [])[0]
                break
            except OSError:
                if server.poll() is not None or time.monotonic() > deadline:
                    raise ValueError('Pianoteq did not start its JSON-RPC server') from None
                time.sleep(0.25)
        if info.get('version') != '9.2.4':
            raise ValueError('unexpected Pianoteq JSON-RPC version')
        ready = True
        rpc(port, 'loadPreset', {'name': name})
        current = rpc(port, 'getInfo', [])[0]['current_preset']
        if current.get('name') != name or current.get('bank'):
            raise ValueError('standalone did not select the exact factory preset')
        rpc(port, 'savePreset', {'name': name, 'bank': BANK})
    finally:
        if server.poll() is None:
            if ready:
                try:
                    rpc(port, 'quit', [])
                except (OSError, ValueError, http.client.HTTPException):
                    server.terminate()
            else:
                server.terminate()
            try:
                server.wait(timeout=30)
            except subprocess.TimeoutExpired:
                server.kill()
                server.wait()
    saved = list((work / 'user/Presets' / BANK).glob('*.fxp'))
    if len(saved) != 1:
        raise ValueError('expected one full factory program from Pianoteq')
    return saved[0]


def device_state(bmz: Path, plugin: Path, class_id: str | None, env, output: Path, load: Path | None = None):
    target = str(plugin) if plugin.suffix.lower() == '.vst3' else 'capture'
    cmd = [bmz, 'devices', 'state', target, '--no-daemon', '--out', output]
    if class_id:
        cmd += ['--class', class_id]
    if load:
        cmd += ['--load', load]
    subprocess.run(cmd, env=env, cwd=output.parent, capture_output=True, check=True, timeout=120)
    return component_state(read_state(output))


def capture(args):
    if args.inspect:
        payload = component_preset(component_state(read_state(args.inspect)))
        lean = identity('LEAN-PRESET') in payload
        print(f'Pianoteq 9.2.4: {len(payload)} PrVK payload bytes, lean={lean}')
        return int(lean)
    if sys.platform != 'linux' or not args.output or (not args.fxp and not args.preset.strip()):
        raise ValueError('capture requires Linux, --output and a preset name or .fxp')
    plugin, class_id, config = resolve_plugin(args.plugin, args.class_id, os.environ)
    standalone = None if args.fxp else (args.pianoteq or plugin.with_suffix('')).expanduser().resolve()
    prefs = (args.prefs or config_root(os.environ) / 'Modartt' / PREFS).expanduser().resolve()
    if not prefs.is_file():
        raise ValueError('missing Pianoteq activation preferences; use --prefs')
    bmz_path = shutil.which(os.path.expanduser(args.bmz))
    if not bmz_path:
        raise ValueError('bmz executable missing; use --bmz or add bin to PATH')
    bmz = Path(bmz_path).resolve()
    output = args.output.expanduser().absolute()
    if output.is_symlink() or (output.exists() and not output.is_file()):
        raise ValueError('expected a plain output file')
    for source in (plugin, config, prefs, standalone, bmz, args.fxp):
        if source and (output.resolve() == source.resolve() or (output.exists() and output.samefile(source))):
            raise ValueError('output must not overwrite an input')
    if plugin.is_dir() and output.resolve().is_relative_to(plugin.resolve()):
        raise ValueError('output must not modify the plugin bundle')
    with isolated_environment(output, prefs, plugin) as (work, copied, env):
        program = args.fxp or factory_program(standalone, args.preset, work, copied, env)
        name = args.fxp.stem if args.fxp else args.preset
        payload, _ = fxp_program(read_state(program))
        require_program(payload, name)
        base = device_state(bmz, plugin, class_id, env, work / 'base.state')
        staged = work / 'staged.state'
        staged.write_bytes(with_program(base, payload))
        checked = device_state(bmz, plugin, class_id, env, work / 'checked.state', staged)
        require_program(component_preset(checked), name)
        staged.write_bytes(checked)
        staged.chmod(0o600)
        os.replace(staged, output)
    print('Saved the plugin-reserialized Pianoteq component state.')
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    action = parser.add_mutually_exclusive_group(required=True)
    action.add_argument('--preset', help='exact, case-sensitive factory name')
    action.add_argument('--fxp', type=Path, help='full user preset named after the preset')
    action.add_argument('--inspect', type=Path, help='check component structure without loading any plugin')
    parser.add_argument('-o', '--output', type=Path, help='destination .state file')
    parser.add_argument('--plugin', default='default', help='VST3 file, bundle or plugins.json alias')
    parser.add_argument('--class', dest='class_id', help='VST3 class ID, overriding the alias')
    parser.add_argument('--pianoteq', type=Path, help='standalone executable (default: VST3 sibling)')
    parser.add_argument('--prefs', type=Path, help='activation preferences (default: Modartt/Pianoteq92.prefs)')
    parser.add_argument('--bmz', default='bmz', help='BMZ executable (default: bmz on PATH)')
    try:
        return capture(parser.parse_args())
    except subprocess.SubprocessError as exc:
        parser.exit(1, f'{parser.prog}: {Path(exc.cmd[0]).name} failed; check installation, activation and class\n')
    except (ValueError, OSError, http.client.HTTPException) as exc:
        parser.exit(1, f'{parser.prog}: {exc}\n')


if __name__ == '__main__':
    sys.exit(main())
