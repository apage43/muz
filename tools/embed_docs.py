#!/usr/bin/env python3
"""Bundle the BMZ manual, compiler signatures and editable module interfaces."""

import argparse
from pathlib import Path
import re

ROOT = Path(__file__).resolve().parents[1]
OUTPUT = ROOT / 'pkg/bmz/embedded_docs.blood'
NAMES = r'("[\w.]+"(?:\s*\|\s*"[\w.]+")*)'


def read(name):
    return (ROOT / name).read_text(encoding='utf-8')


def between(source, start, end):
    return source.split(start, 1)[1].split(end, 1)[0]


def strings(source):
    return re.findall(r'"([\w.]*)"', source)


def optional(arg, required):
    return arg if required else f'[{arg}]'


def calls(source, receiver=''):
    # The evaluator stores the argument vocabulary as space-separated slots.
    # Refuse new entry shapes rather than silently dropping a signature.
    for line in source.splitlines():
        if not line.lstrip().startswith('"'):
            continue
        names, spec = line.strip().removesuffix(',').split(' => ', 1)
        short = re.fullmatch(r'signature\("(.*?)", (\d+)\)', spec)
        if short:
            params, required = short.groups()
            options = {}
        elif spec.startswith('Signature {'):
            options = dict(re.findall(r'(\w+): ("[^"]*"|\d+|true)', spec))
            params = options.get('params', '').strip('"')
            required = options.get('required', 0)
        elif spec.startswith('"') and spec.endswith('"'):
            # Modifier entries share these two keyword-only arguments.
            params, required = spec.strip('"'), 0
            options = {'named': 'except:any only:any'}
        else:
            raise ValueError(f'unrecognized evaluator signature: {line}')
        slots = [optional(slot, i < int(required)) for i, slot in enumerate(params.split())]
        if 'rest' in options:
            slots.append('...' + options['rest'].strip('"'))
        if 'named' in options or 'open' in options:
            slots.append('*')
            slots.extend(f'[{slot}]' for slot in options.get('named', '').strip('"').split())
            if 'open' in options:
                slots.append('...fields')
        for name in strings(names):
            yield f"- `{receiver}{name}({', '.join(slots)})`"


def patch_ports(name, schema):
    if schema.startswith('op_unary('):
        return ['x:' + (strings(schema)[0] or 'scalar')]
    args = between(schema, 'args: [', ']')
    # The oscillator family specializes its general form by hiding ports.
    args = re.sub(r'if general( \|\| wave == 2.0)? { "(\w+)" } else { "" }',
                  lambda m: '"' + (m[2] if name == 'osc' or (m[1] and name == 'osc.square') else '') + '"', args)
    args = args.replace('required: general', 'required: ' + str(name == 'osc').lower())
    args = args.replace('op_opt(freq,', 'op_opt("' + ('freq' if name == 'filter.allpass1' else 'cutoff') + '",')
    ports = []
    for part in re.split(r',\s*(?=op_|Port )', args.strip().rstrip(',')):
        if not part:
            continue
        if part.startswith('Port {'):
            d = dict(re.findall(r'(\w+): "([\w.]*)"', part))
            key = d['name']
            if d.get('alias'):
                key += '|' + d['alias']
            kind = re.search(r'kind: \.(\w+)', part)
            unit = d.get('unit', '')
            if kind:
                unit = 'fixed ' + (unit or ('scalar' if kind[1] == 'Fixed' else kind[1].lower()))
            required = 'required: true' in part
        else:
            if not part.startswith(('op_req(', 'op_opt(', 'op_fixed(')):
                raise ValueError(f'unrecognized {name} port: {part}')
            key, unit = strings(part)[:2]
            required = part.startswith('op_req(')
            if part.startswith('op_fixed('):
                unit = 'fixed ' + (unit or 'scalar')
        if key:
            ports.append(optional(f"{key}:{unit or 'scalar'}", required))
    if 'variadic: true' in schema:
        ports.append('...any')
    return ports


def signals():
    inputs = between(read('pkg/patch/src/expressions.blood'), 'priv fn context_op(', 'priv fn context_input(')
    yield 'Inputs: ' + ', '.join(f'`{s}`' for s in strings(inputs)) + '.\n'
    yield ('Without overrides, `note.brightness` follows `note.velocity`, `note.pressure` is 0 and '
           '`note.expression` is 1. `note.tuning` (`note.expr(3)`) is an independent semitone lane; '
           'apply it explicitly to `note.freq`. See `bmz docs lang` for pitch ramps and pulse centering.\\n')
    ops = between(read('pkg/patch/src/ops.blood'), 'let s = match name {', '_ => return .None')
    # A top-level arm can be a block choosing the opcode, a literal schema,
    # or a unary helper. Ignore the inner matches that choose numeric codes.
    arms = list(re.finditer(NAMES + r' => (?=\{|Schema |op_unary\()', ops))
    for i, arm in enumerate(arms):
        schema = ops[arm.end():arms[i + 1].start() if i + 1 < len(arms) else len(ops)]
        for name in strings(arm[1]):
            ports = patch_ports(name, schema)
            suffix = ' · stateful' if 'state: true' in schema else ''
            yield f"- `{name}({', '.join(ports)})`{suffix}"


def fields():
    src = read('pkg/muse/builtins_signatures.blood')
    record = read('pkg/muse/pattern_records.blood')
    note = between(record, 'pub fn pat_record(', 'priv fn pat_note_field(')
    keys = re.findall(r'put\(mut r, "(\w+)"', note)
    patch = between(record, 'priv fn pat_note_field(', 'priv fn pat_patch(')
    aliases = [key for group in re.findall(r'^        ' + NAMES + ' =>', patch, re.M)
               for key in strings(group) if key not in keys]
    yield read('docs/fields.md').rstrip() + '\n'
    yield 'Read/write: ' + ', '.join(f'`{key}`' for key in keys) + '.\n'
    yield 'Write only: ' + ', '.join(f'`{key}`' for key in sorted(aliases)) + '. Read back `glide_s`, `tags`, `velocity`, respectively.\n'
    pattern = between(src, 'priv fn pattern_signature(', 'priv fn arg_accepts(')
    methods, plain = pattern.split('    }\n    match name {', 1)
    constructors, modifiers = plain.split('        "exempt"', 1)
    yield from calls(constructors)
    yield from calls(methods, 'pattern.')
    yield '\n## Performance modifiers\n\nA function in `with` reads a performed note, optionally its index and the note table. Return a record of changes; guard first and last notes before reading fixed offsets up to eight neighbours away.\n'
    yield ('Compare `n.pitch` to `C4` or a known whole MIDI key such as `60`. Change `release`, not '
           '`gate`, to adjust a performed duration. Preserve the onset when scaling it.\\n')
    lower = read('pkg/perform/lower.blood')
    writes = set(re.findall(r'field != "(\w+)"', lower))
    units = between(lower, 'priv fn field_unit(', 'priv fn offset(')
    for group, unit in re.findall(NAMES + r' => "(\w*)"', units):
        for field in strings(group):
            access = 'read and write' if field in writes else 'read only'
            yield f"- `n.{field}` ({unit or 'number'}, {access})"
    yield ''
    yield from calls('"exempt"' + modifiers)
    yield '\n## Patch signals\n\n`fixed` inputs must be known when the instance is built. Put stateful calls in `node` or `out`; pair `delay.read` with exactly one `delay.write`. `ticks` accepts beats; `scalar` accepts plain values or ratios. Pass `stereo(left, right)` or `stereo(mono)` to `out`.\n'
    yield from signals()
    yield '\n## Values, curves and reflection\n'
    yield from calls(between(src, 'priv fn builtin_signature(', 'priv fn method_signature('))
    methods = between(src, 'priv fn method_signature(', 'priv fn pattern_signature(')
    for kind in ('str', 'curve'):
        yield from calls(between(methods, f'if kind == "{kind}" {{', '_ => return .None'), kind + '.')
    yield '- `device.id(id:str)`\n- `device.with(*, ...fields)`'


def module_reference(folder):
    yield read('docs/' + folder + '.md').rstrip()
    for module in sorted((ROOT / folder).glob('*.mz')):
        yield f'\n## {folder}/{module.name}\n'
        text = module.read_text(encoding='utf-8')
        # Stop at the closing parameter list, not a record/list default or
        # the first line of a multiline declaration. Don't include bodies.
        for decl in re.finditer(r'^(?:fn|patch|let) [a-zA-Z]\w*', text, re.M):
            header = decl[0]
            if not header.startswith('let '):
                depth = 0
                for token in re.compile(r'//[^\n]*|"(?:\\.|[^"\\])*"|[()]').finditer(text, decl.end()):
                    if token[0] == '(':
                        depth += 1
                    elif token[0] == ')':
                        depth -= 1
                        if depth == 0:
                            annotation = re.match(r'[ \t]*:[ \t]*\w+', text[token.end():])
                            header = text[decl.start():token.end()] + (annotation[0] if annotation else '')
                            break
                else:
                    raise ValueError(f'unclosed declaration: {module.name}: {header}')
            yield "- `" + ' '.join(re.sub(r'//[^\n]*', '', header).split()) + '`'


def topics():
    for topic in ('index', 'lang', 'architecture', 'friction'):
        yield topic, read(f'docs/{topic}.md')
    # Only the maintained musician walkthroughs, never the design study,
    # qualification instructions or reference-toolchain comparisons.
    proposal = read('PROPOSAL.md')
    first = between(proposal, '### Write a piece', '### Try the two-track piece')
    tour = between(proposal, '### Try the two-track piece', '### Finish a record')
    record = between(proposal, '### Finish a record', '### Move a piece between BMZ and a DAW')
    together = between(proposal, '### Work together', '## 1. What changes for a musician')
    desk = [read('docs/desk.md'), '## Keys and Sketch', '**Ctrl+N**' + between(first, '**Ctrl+N**', '```sh'),
            '## Listening and tracing', 'On the patch,' + tour.split('On the patch,', 1)[1],
            '## Finish a record', record, '## Work together', together.split('`make test-studio`', 1)[0]]
    yield 'desk', '\n\n'.join(s.strip() for s in desk)
    handoff = between(proposal, '### Move a piece between BMZ and a DAW', '### Work together')
    handoff = '\n\n'.join(p for p in handoff.strip().split('\n\n') if not p.startswith(('Run `make plugin`', '`make test-clap`')))
    yield 'check', read('docs/check.md') + '\n## Move a piece between BMZ and a DAW\n\n' + handoff
    yield 'fields', '\n'.join(fields())
    for folder in ('std', 'packs'):
        yield folder, '\n'.join(module_reference(folder))
    skills = [read('docs/skills.md')]
    for name in ('note', 'request', 'ab', 'visualizer'):
        skills.append(read(f'skills/bmz-{name}/SKILL.md').split('---\n', 2)[2].strip())
    yield 'skills', '\n\n'.join(skills)


def generate():
    lines = ['// Generated by tools/embed_docs.py; edit the manual and compiler metadata instead.',
             'namespace bmz', '', 'priv fn embedded_docs(topic: str) -> Option<str> {', '    match topic {']
    for name, body in topics():
        fence = '#'
        while '"' + fence in body:
            fence += '#'
        lines.append(f'        "{name}" => .Some(r{fence}"{body.strip()}\n"{fence}),')
    lines += ['        _ => .None,', '    }', '}', '']
    return '\n'.join(lines).encode('utf-8')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--check', action='store_true', help='fail on a stale manual')
    options = parser.parse_args()
    data = generate()
    if options.check:
        if not OUTPUT.is_file() or OUTPUT.read_bytes() != data:
            raise SystemExit('stale embedded manual; run python3 tools/embed_docs.py')
    else:
        OUTPUT.write_bytes(data)
