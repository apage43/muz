#!/usr/bin/env python3
"""Wrap, unwrap and compare JUCE state bytes without parsing or rewriting XML.

Use --template to preserve reserved bytes, trailers and the controller in a
BMZ VST3 capture. Without a template, --wrap writes VC2! unless told otherwise.

  juce_state.py --unwrap old.state --payload editable.xml
  juce_state.py --wrap editable.xml --template old.state --state new.state
  juce_state.py --check new.state --xml editable.xml
"""

from dataclasses import dataclass, replace
from pathlib import Path
import argparse
import struct

VC2_MAGIC = b'VC2!'
VSTW_MAGIC = b'VstW'
SURGE_MAGIC = b'sub3'
FORMS = {VC2_MAGIC: 'VC2', VSTW_MAGIC: 'VstW', SURGE_MAGIC: 'sub3'}


def _size(magic: bytes) -> int:
    if magic not in FORMS:
        raise ValueError('unknown container magic')
    return 32 if magic == SURGE_MAGIC else 8


def _split(state: bytes, magic: bytes, start: int) -> tuple[bytes, bytes, bytes]:
    if not state.startswith(magic) or len(state) < start:
        raise ValueError(f'missing or truncated {magic!r} header')
    end = start + struct.unpack_from('<I', state, 4)[0]
    if end > len(state):
        raise ValueError(f'{magic!r} payload exceeds state length')
    return state[start:end], state[:start], state[end:]


def wrap_vc2_state(payload: bytes, trailer: bytes = b'\0') -> bytes:
    return VC2_MAGIC + struct.pack('<I', len(payload)) + payload + trailer


def unwrap_vc2_state(state: bytes) -> tuple[bytes, bytes]:
    payload, _, trailer = _split(state, VC2_MAGIC, 8)
    return payload, trailer


def wrap_vst3_state(payload: bytes, magic: bytes = VSTW_MAGIC, header: bytes | None = None,
                    trailer: bytes = b'') -> bytes:
    size = _size(magic)
    if header is None:
        header = bytes(size)
    if len(header) != size:
        raise ValueError(f'{magic!r} needs a {size}-byte header')
    return magic + struct.pack('<I', len(payload)) + header[8:] + payload + trailer


def unwrap_vst3_state(state: bytes, magic: bytes = VSTW_MAGIC) -> tuple[bytes, bytes, bytes]:
    return _split(state, magic, _size(magic))


@dataclass(frozen=True)
class State:
    form: str
    payload: bytes
    header: bytes = b''
    trailer: bytes = b''
    controller: bytes | None = None

    def encode(self) -> bytes:
        if self.form == 'xml':
            component = self.payload
        elif self.form == 'VC2':
            component = wrap_vc2_state(self.payload, self.trailer)
        else:
            component = wrap_vst3_state(self.payload, self.form.encode('ascii'), self.header or None, self.trailer)
        if self.controller is None:
            return component
        return b'MZV3' + struct.pack('<I', len(component)) + component + self.controller


def decode(state: bytes) -> State:
    controller = None
    if state.startswith(b'MZV3'):
        state, _, controller = _split(state, b'MZV3', 8)
    if state.lstrip().startswith(b'<'):
        return State('xml', state, controller=controller)
    magic = state[:4]
    if magic not in FORMS:
        raise ValueError('expected VC2!, VstW, sub3 or raw XML')
    payload, header, trailer = unwrap_vst3_state(state, magic)
    return State(FORMS[magic], payload, header, trailer, controller)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    action = parser.add_mutually_exclusive_group(required=True)
    action.add_argument('--check', type=Path, metavar='STATE', help='require byte-exact reconstruction')
    action.add_argument('--unwrap', type=Path, metavar='STATE', help='extract the editable payload')
    action.add_argument('--wrap', type=Path, metavar='PAYLOAD', help='encode an edited payload')
    parser.add_argument('--magic', choices=('auto', 'xml', *FORMS.values()), default='auto')
    parser.add_argument('--template', type=Path, help='reuse this envelope with --wrap')
    parser.add_argument('--state', type=Path, help='destination for --wrap')
    parser.add_argument('--payload', type=Path, help='destination for --unwrap')
    parser.add_argument('--xml', type=Path, help='also compare the payload with this file for --check')
    args = parser.parse_args()
    if bool(args.wrap) != bool(args.state) or (args.template and not args.wrap):
        parser.error('use --wrap with --state and optionally --template')
    if bool(args.unwrap) != bool(args.payload) or (args.xml and not args.check):
        parser.error('use --unwrap with --payload or --check with optional --xml')
    try:
        source = args.check or args.unwrap or args.template
        if source:
            stored = source.read_bytes()
            state = decode(stored)
            if args.magic not in ('auto', state.form):
                raise ValueError(f'expected {args.magic}, found {state.form}')
        else:
            form = 'VC2' if args.magic == 'auto' else args.magic
            state = State(form, b'', trailer=b'\0' if form == 'VC2' else b'')
        if args.check:
            if state.encode() != stored:
                raise ValueError('round-trip differs from stored state')
            if args.xml and args.xml.read_bytes() != state.payload:
                raise ValueError('payload differs from the supplied file')
            print(f'{state.form} round-trip matches ({len(stored)} bytes, {len(state.payload)} payload bytes)')
        elif args.unwrap:
            args.payload.write_bytes(state.payload)
        else:
            args.state.write_bytes(replace(state, payload=args.wrap.read_bytes()).encode())
    except (OSError, ValueError, struct.error) as exc:
        parser.exit(1, f'{parser.prog}: {exc}\n')


if __name__ == '__main__':
    main()
