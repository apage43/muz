#!/usr/bin/env python3
"""Recover Muz2's raw MZDS v1 built-ins in a NEW DAWProject archive.

  python3 tools/recover_dawproject.py old.dawproject -o new.dawproject \
    --bmz build/bmz --plugin build/BMZ.clap

Loads only the supplied BMZ plug-in, never a path in the archive. Device
recovery is not a guarantee that the current DSP sounds like the old build.
"""

import argparse
from base64 import b64encode
from hashlib import sha256
import json
import math
import os
from pathlib import Path, PurePosixPath
import shutil
import struct
import subprocess
import tempfile
import xml.etree.ElementTree as ET
from zipfile import BadZipFile, ZipFile


ROLES = {'instrument': ('instrument', 'BMZ'), 'audioFX': ('fx', 'BMZ FX')}
OLD = 'com.plausiblyreliable.muz2.'
NEW = 'com.plausiblyreliable.bmz.'


def read_member(archive, name, limit):
    if archive.getinfo(name).file_size > limit:
        raise ValueError('project XML or device state exceeds the size limit')
    return archive.read(name)


def convert(bmz, plugin, role, raw, work):
    # The Blood decoder checks the complete writer layout, names, voice mode,
    # finite values and supported schema upgrades. Do not just flip version 1.
    source, dest = work / 'old.state', work / 'new.clap-preset'
    source.write_bytes(raw)
    ident = NEW + role
    result = subprocess.run([bmz, 'devices', 'state', plugin, '--class', ident, '--no-daemon',
                             '--load', source, '-o', dest], cwd=work, timeout=30,
                            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL)
    if result.returncode:
        raise ValueError('BMZ could not restore this device; re-export from source')
    data = dest.read_bytes()
    header = b'clap' + struct.pack('>I', len(ident)) + ident.encode()
    if not data.startswith(header + b'MZDS\x02\0\0\0'):
        raise ValueError('unexpected re-saved class or state version')
    return data, data[len(header):]


def controls(device, spec, lanes, raw, chunk, kind):
    # Older exports use physical values even on automated CLAP parameters.
    # Bitwig expects the parameter and its points in the same normalized range.
    # The old writer mirrored every slot in XML. Reject divergent edits or
    # wrong slot identities rather than choosing one representation silently.
    offset = 12 + len(kind.encode())
    params = device.findall('Parameters/RealParameter')
    if struct.unpack_from('<I', raw, offset)[0] != len(params) or len(params) > len(spec):
        raise ValueError('incomplete parameter list')
    if chunk[8:offset] != raw[8:offset]:
        raise ValueError('device changed during recovery')
    offset += 4
    for slot, param in enumerate(params):
        name = param.attrib['name'].encode()
        value = struct.pack('<f', float(param.attrib['value']))
        entry = struct.pack('<HI', slot, len(name)) + name + value
        if (slot != int(param.attrib['parameterID']) or spec[slot]['id'] != param.attrib['name']
                or not raw.startswith(entry, offset) or not chunk.startswith(entry, offset)):
            raise ValueError('parameter identity or value mismatch')
        offset += len(entry)
        curves = lanes.get(param.attrib['id'])
        if not curves:
            continue
        lo, hi = (float(param.attrib[k]) for k in ('min', 'max'))
        if not lo < hi or any(struct.pack('<f', spec[slot][k]) != struct.pack('<f', bound)
                              for k, bound in [('min', lo), ('max', hi)]):
            raise ValueError('cannot map automation to changed parameter bounds')
        for value in [param, *(point for curve in curves for point in curve.findall('RealPoint'))]:
            x = float(value.attrib['value'])
            if not math.isfinite(x) or not lo <= x <= hi:
                raise ValueError('automation outside the saved parameter range')
            value.set('value', str((x - lo) / (hi - lo)))
        for curve in curves:
            if curve.get('unit') != param.get('unit') or any(p.tag not in ('Target', 'RealPoint') for p in curve):
                raise ValueError('unrecognized automation representation')
            curve.set('unit', 'normalized')
        param.attrib.update(unit='normalized', min='0', max='1')


def recover(archive, output, work, bmz, plugin, keep_patches):
    names = set()
    for entry in archive.infolist():
        name = entry.filename
        path = PurePosixPath(name)
        if name in names or path.is_absolute() or '..' in path.parts or '\\' in name:
            raise ValueError('unsafe or duplicate archive member')
        names.add(name)
    document = ET.fromstring(read_member(archive, 'project.xml', 64 << 20))
    if document.tag != 'Project' or document.get('version') != '1.0':
        raise ValueError('expected a DAWProject 1.0 project')
    ids = set()
    for element in document.iter():
        if 'id' in element.attrib:
            ident = element.attrib['id']
            if ident in ids:
                raise ValueError('ambiguous project ID')
            ids.add(ident)
    version = subprocess.check_output([bmz, '--version'], cwd=work, text=True, timeout=15).split()[1]
    catalog = json.loads(subprocess.check_output([bmz, 'devices', 'list', '--no-daemon', '--json'],
                                                cwd=work, timeout=15))
    specs = {row['type_id']: row['params'] for row in catalog}
    lanes = {}
    for curve in document.iter('Points'):
        target = curve.find('Target')
        if target is not None and 'parameter' in target.attrib:
            lanes.setdefault(target.attrib['parameter'], []).append(curve)
    replaced = set()
    recovered = untouched = 0
    with ZipFile(output, 'w') as result:
        for device in document.iter('ClapPlugin'):
            old = device.get('deviceID', '')
            if not old.startswith(OLD):
                continue
            role, title = ROLES[device.attrib['deviceRole']]
            state, = device.findall('State')
            path = state.attrib['path']
            if old != OLD + role or state.get('external', 'false') != 'false' or not path.startswith('plugins/'):
                raise ValueError('unexpected legacy class, role or state location')
            raw = read_member(archive, path, 16 << 20)
            if not raw.startswith(b'MZDS\1\0\0\0') or device.get('comment') != 'muz2-state:' + b64encode(raw).decode():
                raise ValueError('expected a raw v1 state matching its XML copy')
            if len(raw) < 16:
                raise ValueError('truncated state')
            size, = struct.unpack_from('<I', raw, 8)
            if not 0 < size <= len(raw) - 16:
                raise ValueError('invalid device type length')
            kind = raw[12:12 + size].decode()
            if kind.startswith('patch.'):
                if not keep_patches:
                    raise ValueError('v1 patch lacks its parameter schema; re-export from source or use --keep-patches')
                untouched += 1
                continue
            if kind not in specs:
                raise ValueError('unsupported built-in device')
            data, chunk = convert(bmz, plugin, role, raw, work)
            controls(device, specs[kind], lanes, raw, chunk, kind)
            name = f'plugins/{sha256(data).hexdigest()}.clap-preset'
            if name in names:
                raise ValueError('new preset path already exists in the original')
            if name not in result.NameToInfo:
                result.writestr(name, data)
            device.attrib.update(deviceID=NEW + role, deviceName=title, pluginVersion=version,
                                 comment='muz2-state:' + b64encode(chunk).decode())
            state.set('path', name)
            replaced.add(path)
            recovered += 1
        if not recovered:
            raise ValueError('no recoverable Muz2 v1 built-ins')
        result.writestr('project.xml', ET.tostring(document, encoding='utf-8', xml_declaration=True))
        # Never extract member paths. Stream large embedded references verbatim.
        replaced.difference_update(e.get('path') for e in document.iter())
        for entry in archive.infolist():
            if entry.filename != 'project.xml' and entry.filename not in replaced:
                with archive.open(entry) as src, result.open(entry.filename, 'w', force_zip64=entry.file_size >= 2**31) as dst:
                    shutil.copyfileobj(src, dst)
    return recovered, untouched


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('source', type=Path)
    parser.add_argument('-o', '--out', type=Path, required=True, help='new .dawproject file; never replaced')
    parser.add_argument('--bmz', type=Path, required=True, help='matching bmz executable')
    parser.add_argument('--plugin', type=Path, required=True, help='trusted BMZ.clap from the same installation')
    parser.add_argument('--keep-patches', action='store_true', help='leave unsupported patches pointing at Muz2, possibly silent')
    args = parser.parse_args()
    if args.out.suffix.lower() != '.dawproject' or os.path.lexists(args.out):
        parser.error('choose a new .dawproject destination')
    try:
        with tempfile.TemporaryDirectory(dir=args.out.parent) as scratch, ZipFile(args.source) as archive:
            work = Path(scratch).resolve()
            dest = work / 'recovered.dawproject'
            count, pending = recover(archive, dest, work, args.bmz.resolve(strict=True),
                                     args.plugin.resolve(strict=True), args.keep_patches)
            os.link(dest, args.out)  # publish only the completed ZIP, without replacement
    except (OSError, BadZipFile, ET.ParseError, ValueError, OverflowError, IndexError, KeyError, struct.error,
            subprocess.SubprocessError, RuntimeError) as exc:
        parser.exit(1, f'{parser.prog}: {exc}\n')
    print(f'Recovered {count} built-in devices. Check automation, routing and sound before adopting the copy.')
    if pending:
        print(f'PARTIAL: {pending} unresolved Muz2 patches retained; these may be silent. Re-export from source.')


if __name__ == '__main__':
    main()
